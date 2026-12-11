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
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct FillsCursorState {
    pub(super) applied: HashMap<String, AppliedFill>,
    pub(super) unresolved: HashSet<String>,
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

// The same unambiguous key is used by the route and the string-keyed maker OMS.
fn fill_dedup_key(fill: &ArcusFillSnap) -> String {
    format!(
        "{}:{}:{}{}",
        fill.market_id,
        fill.order_id.len(),
        fill.order_id,
        fill.trade_id
    )
}

#[derive(Debug, Clone)]
pub(super) struct AppliedFill {
    evidence: ArcusFillSnap,
    matched_order: Option<u64>,
}

impl ArcusFillSnap {
    fn validate(&self, latest_us: u64) -> Result<()> {
        ensure!(
            !self.trade_id.trim().is_empty() && !self.order_id.trim().is_empty(),
            "empty Arcus fill identity"
        );
        ensure!(
            self.created_at_us > 0 && self.created_at_us <= latest_us,
            "unusable Arcus fill timestamp"
        );
        ensure!(
            self.qty > Decimal::ZERO && self.price > Decimal::ZERO,
            "Arcus fill has unusable size/price"
        );
        Ok(())
    }

    fn merge_evidence(&mut self, other: &Self) -> Result<()> {
        ensure!(
            self.side == other.side
                && self.role.eq_ignore_ascii_case(&other.role)
                && self.qty == other.qty
                && self.price == other.price
                && self.created_at_us == other.created_at_us
                && self
                    .client_id
                    .as_ref()
                    .zip(other.client_id.as_ref())
                    .is_none_or(|(a, b)| a == b)
                && self.fee_usd.zip(other.fee_usd).is_none_or(|(a, b)| a == b),
            "conflicting observations of the same Arcus fill"
        );
        if self.client_id.is_none() {
            self.client_id.clone_from(&other.client_id);
        }
        if self.fee_usd.is_none() {
            self.fee_usd = other.fee_usd;
        }
        Ok(())
    }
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
            collected.push(f);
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

    apply_arcus_fills(
        ctx.api.arcus_market_id(),
        collected,
        ctx.engine,
        ctx.oms,
        ctx.journal,
        ctx.cursor,
        clock,
    )?;
    Ok(FillsPollOutcome::Complete)
}

pub(crate) fn apply_arcus_fills<C: Clock>(
    target_market_id: u16,
    fills: impl IntoIterator<Item = ArcusFillSnap>,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    cursor: &mut FillsCursorState,
    clock: &C,
) -> Result<()> {
    let now_ms = clock.now_unix_ms();
    let latest_us = now_ms
        .saturating_add(engine.config().max_venue_clock_skew_ms)
        .saturating_mul(1_000)
        .saturating_add(999);
    let mut grouped = HashMap::<String, ArcusFillSnap>::new();
    let mut rejected = None;
    let mut latest_applied = cursor.last_fill_ts_us;
    for fill in fills
        .into_iter()
        .filter(|f| f.market_id == target_market_id)
    {
        if let Err(error) = fill.validate(latest_us) {
            rejected.get_or_insert(error);
            continue;
        }
        match grouped.entry(fill_dedup_key(&fill)) {
            Entry::Vacant(entry) => {
                entry.insert(fill);
            }
            Entry::Occupied(mut entry) => {
                if let Err(error) = entry.get_mut().merge_evidence(&fill) {
                    cursor.unresolved.insert(entry.key().clone());
                    rejected.get_or_insert(error);
                }
            }
        }
    }
    let mut sorted: Vec<_> = grouped.into_iter().collect();
    sorted.sort_unstable_by(|(_, a), (_, b)| {
        (a.created_at_us, &a.trade_id, &a.order_id).cmp(&(
            b.created_at_us,
            &b.trade_id,
            &b.order_id,
        ))
    });
    for (trade_key, fill) in sorted {
        if cursor.unresolved.contains(&trade_key) {
            continue;
        }
        if let Some(prev) = cursor.applied.get_mut(&trade_key) {
            let learned_client_id = prev.evidence.client_id.is_none() && fill.client_id.is_some();
            if let Err(error) = prev.evidence.merge_evidence(&fill) {
                cursor.unresolved.insert(trade_key);
                rejected.get_or_insert(error);
                continue;
            }
            if learned_client_id
                && let Some(seq) = matched_order(&prev.evidence, oms)
                && Some(seq) != prev.matched_order
            {
                // The first (orphan) fill is already in position and hedge accounting.
                // Let order reconciliation resolve the newly identified reservation.
                oms.mark_reconcile_conflict(seq);
                if let Some(original) = prev.matched_order {
                    oms.mark_reconcile_conflict(original);
                }
            }
            latest_applied = latest_applied.max(prev.evidence.created_at_us);
            continue;
        }
        // Position can change before hedge enqueue or the terminal journal write fails.
        // Keep the original backfill window while an identity requires reconciliation.
        let matched_order = match apply_new_fill(&trade_key, &fill, engine, oms, journal, clock) {
            Ok(seq) => seq,
            Err(error) => {
                cursor.unresolved.insert(trade_key);
                engine.latch_external_halt();
                return Err(error);
            }
        };
        latest_applied = latest_applied.max(fill.created_at_us);
        cursor.applied.insert(
            trade_key,
            AppliedFill {
                evidence: fill,
                matched_order,
            },
        );
    }
    if let Some(error) = rejected {
        engine.latch_external_halt();
        return Err(error);
    }
    ensure!(
        cursor.unresolved.is_empty(),
        "previous Arcus fill application incomplete or conflicting; reconciliation required"
    );
    cursor.last_fill_ts_us = latest_applied;
    Ok(())
}

fn matched_order(fill: &ArcusFillSnap, oms: &mut ArcusMakerOms) -> Option<u64> {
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
    }
}

fn apply_new_fill<C: Clock>(
    trade_key: &str,
    fill: &ArcusFillSnap,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    clock: &C,
) -> Result<Option<u64>> {
    let qty = fill.qty.to_f64().context("invalid Arcus fill size")?;
    let price = fill.price.to_f64().context("invalid Arcus fill price")?;
    let now_ms = clock.now_unix_ms();
    let matched_seq = matched_order(fill, oms);
    engine.on_passive_fill_with_actual_fee(
        now_ms,
        fill.side,
        matched_seq,
        qty,
        price,
        fill.fee_usd
            .map(|fee| fee.to_f64().context("invalid Arcus fill fee"))
            .transpose()?,
    )?;
    if let Some(released) = oms.on_trade_fill_observed(
        trade_key,
        fill.client_id.as_deref(),
        Some(fill.order_id.as_str()),
        qty,
    ) {
        let status = released
            .terminal_status
            .clone()
            .unwrap_or_else(|| "filled".to_owned());
        release_order(&released, &status, price, engine, journal, clock)?;
    }
    Ok(matched_seq)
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
            if crate::order_budget::looks_like_rate_limit_error(message) {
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
