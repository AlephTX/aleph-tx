use super::venues::{ArcusFillSnap, CanaryVenueApi};
use super::{
    FILLS_BACKFILL_MAX_WEIGHT, FILLS_MAX_PAGES, FILLS_PAGE_LIMIT, MAX_FILLS_BUDGET_WAIT_MS,
    bail_if_rate_limited, parse_retry_after_ms,
};
use crate::exchanges::arcus::HistoryWindow;
use crate::execution::ExecutionJournal;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_FILLS_BASE, ArcusThreePoolBudget, IpReadBucketGuard,
    arcus_fills_post_flight_weight,
};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverEngine, CancelRpcOutcome, OrderIdentityLookup, TrackedMakerOrder,
    TurnoverIntentTerminalInput, turnover_intent_terminal_record,
};
use aleph_domain::Clock;
use anyhow::{Result, bail};
use std::collections::HashSet;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct FillsCursorState {
    pub(crate) seen_trade_ids: HashSet<String>,
    pub(crate) last_fill_ts_us: u64,
    pub(crate) last_fills_poll_ms: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PollFillsReq {
    pub(crate) force_poll: bool,
    pub(crate) min_interval_ms: u64,
    pub(crate) from_us_override: Option<u64>,
}

pub(crate) struct FillsSyncCtx<'a> {
    pub(crate) api: &'a dyn CanaryVenueApi,
    pub(crate) ip_bucket: &'a mut IpReadBucketGuard,
    pub(crate) engine: &'a mut ArcusRhTurnoverEngine,
    pub(crate) oms: &'a mut ArcusMakerOms,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) cursor: &'a mut FillsCursorState,
}

pub(crate) struct WsEventCtx<'a> {
    pub(crate) api: &'a dyn CanaryVenueApi,
    pub(crate) arcus_budget: &'a mut ArcusThreePoolBudget,
    pub(crate) engine: &'a mut ArcusRhTurnoverEngine,
    pub(crate) oms: &'a mut ArcusMakerOms,
    pub(crate) journal: &'a mut ExecutionJournal,
    pub(crate) cursor: &'a mut FillsCursorState,
    pub(crate) ws_state: &'a mut PrivateWsRecoveryState,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PrivateWsRecoveryState {
    pub(crate) ws_configured: bool,
    pub(crate) healthy: bool,
    pub(crate) seen_orders_snapshot: bool,
    pub(crate) seen_fills_snapshot: bool,
    pub(crate) needs_fill_backfill: bool,
    pub(crate) disconnect_watermark_us: Option<u64>,
    pub(crate) session_fill_floor_us: u64,
    pub(crate) latest_pos_seq: Option<u64>,
    pub(crate) pending_pos_check: Option<(f64, Option<u64>, u64, bool)>,
    pub(crate) position_mismatch_active: bool,
    pub(crate) backfill_deferred_since_ms: Option<u64>,
}

impl PrivateWsRecoveryState {
    pub(crate) fn new(session_fill_floor_us: u64) -> Self {
        Self {
            session_fill_floor_us,
            ..Self::default()
        }
    }

    pub(crate) fn record_backfill(
        &mut self,
        outcome: FillsPollOutcome,
        now_ms: u64,
        engine: &mut ArcusRhTurnoverEngine,
    ) -> Result<()> {
        if outcome.is_complete() {
            self.backfill_deferred_since_ms = None;
            return Ok(());
        }
        let since = *self.backfill_deferred_since_ms.get_or_insert(now_ms);
        let waited_ms = now_ms.saturating_sub(since);
        if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
            engine.latch_external_halt();
            bail!("Arcus mandatory fills backfill deferred for {waited_ms} ms without IP budget");
        }
        Ok(())
    }

    pub(crate) fn clear_position_check(&mut self) {
        self.pending_pos_check = None;
        self.position_mismatch_active = false;
        if !self.needs_fill_backfill {
            self.backfill_deferred_since_ms = None;
        }
    }

    pub(crate) fn mark_stream_interrupted(&mut self, watermark_us: u64) {
        self.healthy = false;
        self.seen_orders_snapshot = false;
        self.seen_fills_snapshot = false;
        self.needs_fill_backfill = true;
        self.disconnect_watermark_us.get_or_insert(watermark_us);
    }

    pub(crate) fn try_mark_healthy(&mut self, has_rx: bool) {
        if has_rx
            && !self.needs_fill_backfill
            && self.seen_orders_snapshot
            && self.seen_fills_snapshot
        {
            self.healthy = true;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FillsPollOutcome {
    Deferred,
    Complete,
}

impl FillsPollOutcome {
    pub(crate) fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

/// Dedup key for an Arcus fill: `(marketId, orderId, tradeId)`.
pub(crate) fn fill_dedup_key(fill: &ArcusFillSnap) -> String {
    format!("{}:{}:{}", fill.market_id, fill.order_id, fill.trade_id)
}

pub(crate) async fn mandatory_fills_backfill<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    clock: &C,
    ctx_label: &str,
) -> Result<()> {
    let start_ms = clock.now_unix_ms();
    let Some(wait_ms) = ctx
        .ip_bucket
        .ms_until_acquirable(start_ms, FILLS_BACKFILL_MAX_WEIGHT)
    else {
        ctx.engine.latch_external_halt();
        bail!("{ctx_label}: Arcus IP read bucket cannot fund a fills backfill");
    };
    if wait_ms > MAX_FILLS_BUDGET_WAIT_MS {
        ctx.engine.latch_external_halt();
        bail!("{ctx_label}: Arcus IP read bucket needs {wait_ms} ms to fund a fills backfill");
    }
    if wait_ms > 0 {
        tracing::warn!(
            wait_ms,
            "{ctx_label}: waiting for IP read budget before fills backfill"
        );
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }
    let outcome = poll_arcus_fills_paginated(
        ctx,
        clock.now_unix_ms(),
        PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: None,
        },
        clock,
    )
    .await?;
    if !outcome.is_complete() {
        ctx.engine.latch_external_halt();
        bail!("{ctx_label}: Arcus fills backfill still unfunded after waiting {wait_ms} ms");
    }
    Ok(())
}

pub(crate) async fn try_nonblocking_cost_breaker_eval<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    last_cost_breaker_eval_ms: &mut u64,
    loop_now_ms: u64,
    clock: &C,
) -> Result<bool> {
    if ctx.engine.pending_hedge_net_qty().abs() > 1e-12 {
        return Ok(false);
    }
    let polled = poll_arcus_fills_paginated(
        ctx,
        loop_now_ms,
        PollFillsReq {
            force_poll: true,
            min_interval_ms: 0,
            from_us_override: None,
        },
        clock,
    )
    .await?;
    if !polled.is_complete() {
        return Ok(false);
    }
    let eval_now = clock.now_unix_ms();
    let arc_vol = ctx.engine.metrics().arcus_volume_usd;
    let arc_fees = ctx.engine.arcus_fees_usd();
    ctx.engine
        .evaluate_reconciled_cost_breaker_with_rh(eval_now, arc_vol, arc_fees, None)?;
    *last_cost_breaker_eval_ms = eval_now;
    Ok(true)
}

pub(crate) async fn poll_arcus_fills_paginated<C: Clock>(
    ctx: &mut FillsSyncCtx<'_>,
    now_ms: u64,
    req: PollFillsReq,
    clock: &C,
) -> Result<FillsPollOutcome> {
    if !req.force_poll && now_ms.saturating_sub(ctx.cursor.last_fills_poll_ms) < req.min_interval_ms
    {
        return Ok(FillsPollOutcome::Deferred);
    }
    if ctx.ip_bucket.is_halted() {
        ctx.engine.latch_external_halt();
        bail!("Arcus IP read bucket halted");
    }
    match ctx
        .ip_bucket
        .ms_until_acquirable(now_ms, FILLS_BACKFILL_MAX_WEIGHT)
    {
        Some(0) => {}
        Some(_) => return Ok(FillsPollOutcome::Deferred),
        None => {
            ctx.engine.latch_external_halt();
            bail!(
                "Arcus IP read bucket capacity {} cannot fund a {FILLS_BACKFILL_MAX_WEIGHT}-weight fills backfill",
                ctx.ip_bucket.capacity()
            );
        }
    }
    ctx.cursor.last_fills_poll_ms = now_ms;

    let base_from_us = req.from_us_override.unwrap_or(ctx.cursor.last_fill_ts_us);
    let from_us = base_from_us.saturating_sub(1_000_000);
    let mut cursor_to_us: Option<u64> = None;
    let mut collected = Vec::new();
    let mut page_seen_ids: HashSet<String> = HashSet::new();
    let mut complete = false;

    for _ in 0..FILLS_MAX_PAGES {
        let win = HistoryWindow {
            from_us: Some(from_us),
            to_us: cursor_to_us,
            limit: Some(FILLS_PAGE_LIMIT),
        };
        let page = match ctx.api.arcus_fills(&win).await {
            Ok(p) => {
                ctx.ip_bucket.record_success();
                ctx.ip_bucket.consume_post_flight(
                    now_ms,
                    ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(p.len()),
                );
                p
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ctx.ip_bucket),
                    None,
                    ctx.engine,
                    clock.now_unix_ms(),
                    "Arcus /v1/fills",
                )?;
                return Err(err);
            }
        };
        let page_len = page.len();
        let mut min_ts = u64::MAX;
        for f in page {
            min_ts = min_ts.min(f.created_at_us);
            if page_seen_ids.insert(fill_dedup_key(&f)) {
                collected.push(f);
            }
        }
        if page_len < usize::from(FILLS_PAGE_LIMIT) {
            complete = true;
            break;
        }
        let next_to = min_ts.saturating_add(1);
        if cursor_to_us.is_some_and(|prev| next_to >= prev) {
            ctx.engine.latch_external_halt();
            bail!(
                "Arcus /v1/fills cursor cannot advance: {FILLS_PAGE_LIMIT}+ fills at createdAt {min_ts}"
            );
        }
        cursor_to_us = Some(next_to);
    }
    if !complete {
        ctx.engine.latch_external_halt();
        bail!(
            "Arcus /v1/fills window from {from_us} exceeds {FILLS_MAX_PAGES} pages of {FILLS_PAGE_LIMIT}"
        );
    }

    collected.sort_by(|a, b| {
        a.created_at_us
            .cmp(&b.created_at_us)
            .then_with(|| a.trade_id.cmp(&b.trade_id))
    });

    let market_id = ctx.api.arcus_market_id();
    for fill in collected {
        ctx.cursor.last_fill_ts_us = ctx.cursor.last_fill_ts_us.max(fill.created_at_us);
        apply_arcus_fill(
            market_id,
            &fill,
            ctx.engine,
            ctx.oms,
            ctx.journal,
            &mut ctx.cursor.seen_trade_ids,
            clock,
        )?;
    }
    Ok(FillsPollOutcome::Complete)
}

pub(crate) fn apply_arcus_fill<C: Clock>(
    target_market_id: u16,
    fill: &ArcusFillSnap,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    clock: &C,
) -> Result<()> {
    if fill.market_id != target_market_id {
        return Ok(());
    }
    if !(fill.qty.is_finite() && fill.qty > 0.0 && fill.price.is_finite() && fill.price > 0.0) {
        engine.latch_external_halt();
        bail!(
            "Arcus fill {} on order {} has unusable size/price ({}, {})",
            fill.trade_id,
            fill.order_id,
            fill.qty,
            fill.price
        );
    }
    let trade_key = fill_dedup_key(fill);
    if seen_trade_ids.contains(&trade_key) {
        return Ok(());
    }
    seen_trade_ids.insert(trade_key.clone());
    let now_ms = clock.now_unix_ms();
    let matched_seq =
        match oms.lookup_order_identity(fill.client_id.as_deref(), Some(fill.order_id.as_str())) {
            OrderIdentityLookup::Matched(seq) => Some(seq),
            OrderIdentityLookup::NotFound => None,
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => {
                oms.mark_identity_conflict(by_client_id, by_order_id);
                None
            }
            OrderIdentityLookup::RetiredConflict { by_client_id } => {
                oms.mark_reconcile_conflict(by_client_id);
                None
            }
        };
    engine.on_passive_fill_with_actual_fee(
        now_ms,
        fill.side,
        matched_seq,
        fill.qty,
        fill.price,
        fill.fee_usd,
    )?;
    if let Some(released) = oms.on_trade_fill_observed(
        &trade_key,
        fill.client_id.as_deref(),
        Some(fill.order_id.as_str()),
        fill.qty,
    ) {
        let status = released
            .terminal_status
            .clone()
            .unwrap_or_else(|| "filled".to_owned());
        release_order(&released, &status, fill.price, engine, journal, clock)?;
    }
    Ok(())
}

pub(crate) enum CancelBudgetRef<'a> {
    IpRead(&'a mut IpReadBucketGuard),
    ThreePool(&'a mut ArcusThreePoolBudget),
}

pub(crate) fn handle_cancel_rpc_outcome(
    order_seq: u64,
    outcome: CancelRpcOutcome,
    budget: CancelBudgetRef<'_>,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    now_ms: u64,
    ctx_label: &str,
) -> Result<()> {
    let rate_limit_hit = match outcome {
        CancelRpcOutcome::RateLimited {
            retry_after_ms,
            ref message,
        } => Some((retry_after_ms, message.clone())),
        CancelRpcOutcome::Uncertain { ref message } => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("429")
                || lower.contains("rate limit")
                || lower.contains("rate-limit")
                || lower.contains("rate_limit")
            {
                Some((parse_retry_after_ms(message), message.clone()))
            } else {
                None
            }
        }
        _ => None,
    };
    if let Some((retry_after, message)) = rate_limit_hit {
        match budget {
            CancelBudgetRef::IpRead(ip_bucket) => {
                let _ = ip_bucket.record_rate_limit(now_ms, retry_after);
            }
            CancelBudgetRef::ThreePool(arcus_budget) => {
                let _ = arcus_budget.ip_read.record_rate_limit(now_ms, retry_after);
                let _ = arcus_budget.record_write_rate_limit(now_ms, retry_after);
            }
        }
        engine.latch_external_halt();
        bail!("{ctx_label} rate-limited: {message}");
    }
    oms.on_cancel_response(order_seq, &outcome, now_ms);
    Ok(())
}

pub(crate) fn release_order<C: Clock>(
    released: &TrackedMakerOrder,
    status: &str,
    avg_px: f64,
    engine: &mut ArcusRhTurnoverEngine,
    journal: &mut ExecutionJournal,
    clock: &C,
) -> Result<()> {
    let now_ms = clock.now_unix_ms();
    let m = engine.metrics();
    journal.append(&turnover_intent_terminal_record(
        TurnoverIntentTerminalInput {
            intent_id: &released.intent_id,
            order_id: released.order_id.clone(),
            status,
            filled_qty: released.applied_fill_qty(),
            avg_px,
            arc_pos: m.arc_confirmed_pos,
            rh_pos: m.rh_confirmed_pos,
            journal_ms: now_ms,
        },
    )?)?;
    engine.on_cancel_ack(now_ms, released.side, Some(released.order_seq))
}
