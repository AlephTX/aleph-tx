//! Stop-only evidence and shared deadlines. A timeout never proves zero fill.
use super::super::leg2::slices::{SlicePlanRequest, is_slice_venue_legal};
use super::{PairBasisCoordinator, fresh_monotonic_fence};
use crate::order_budget::rest_load::{ReceiptGap, StopOrderTrace};
use crate::runtime::venue_port::{
    FencedIoc, FencedObservation, LegRole, OrderTimeInForce, RecoveryLookup, VenueKind,
    VenueOrderReq, VenueOrderStatus, VenuePort, looks_like_rate_limit, verification_error,
};
use crate::strategy::pair_basis::{dispatch, ids::OrderPurpose};
use aleph_domain::JournalNs;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(in crate::strategy::pair_basis::exec) struct StopState {
    pub(super) fenced: Option<Box<(LegRole, FencedIoc, Option<FencedObservation>)>>,
    pub(super) dispatched: bool,
    pub(super) unverified: bool,
    pub(super) journal_error: bool,
    pub(super) prior_passive: std::sync::Arc<super::SweepFences>,
    pub(in crate::strategy::pair_basis::exec) passive: Option<std::sync::Arc<super::SweepFences>>,
}

impl StopState {
    pub(in crate::strategy::pair_basis::exec) fn blocks_flatten(&self) -> bool {
        self.unverified || self.journal_error
    }
}

#[derive(Debug)]
struct LocalPreSendAbort(anyhow::Error);

impl std::fmt::Display for LocalPreSendAbort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for LocalPreSendAbort {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

use super::budget::{Reads, ShutdownBudget};

impl ShutdownBudget {
    /// A separate, explicitly invoked manual recovery. Share the bounded
    /// history weight, per-probe deadline and sweep reserve across all slots.
    pub(crate) async fn probe_arcus_prior<T>(
        &mut self,
        known_oid: bool,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let mut allowance = self.begin_slot();
        self.probe(
            &mut allowance,
            Reads::lookup(VenueKind::Arcus, known_oid)?,
            work,
        )
        .await
    }
}

pub(super) struct StopOrder {
    pub leg: LegRole,
    pub limits: SlicePlanRequest,
    pub px: Decimal,
    pub depeg: Decimal,
    pub valid_until_ms: u64,
}
impl StopOrder {
    /// Stop has no fresh FX oracle. For different settlement currencies use
    /// both edges of the configured per-currency USD band on both legs. Never
    /// claim that the band proves the current peg.
    pub(super) fn check_price(&self, px: Decimal) -> Result<()> {
        dispatch::check_shutdown_limit(self.limits.is_buy, self.px, px)?;
        let wire = SlicePlanRequest {
            cap_px_usd: px
                .checked_mul(Decimal::ONE + self.depeg)
                .context("shutdown USD cap overflow")?,
            min_notional_px_usd: px
                .checked_mul(Decimal::ONE - self.depeg)
                .context("shutdown USD floor overflow")?,
            ..self.limits
        };
        ensure!(
            is_slice_venue_legal(wire.total_qty, wire.leg_pos, &wire),
            "shutdown order violates venue or cap constraints"
        );
        Ok(())
    }
}
pub(super) struct StopPass<'a> {
    pub budget: &'a mut ShutdownBudget,
    pub allowance: Duration,
    pub sent: bool,
    pub paired: bool,
    /// One portfolio-only continuation. Any uncertain receipt disarms it,
    /// including a subsequently proven terminal from the recovery path.
    pub allow_residual: bool,
    pub standby: Duration,
    pub now_ms: u64,
    pub start: Instant,
}
impl StopPass<'_> {
    /// Keep half the slot proof time for a second lost receipt. Unspent
    /// first-leg allowance rolls forward when transitioning to the hedge leg.
    pub fn reserve_pair(&mut self) {
        self.paired = true;
        self.standby = self.allowance / 2;
        self.allowance -= self.standby;
    }
    pub fn start_hedge(&mut self) {
        self.allowance += std::mem::take(&mut self.standby);
    }
    fn send_deadline(&self) -> Instant {
        if self.paired {
            // In addition to both proof windows reserve a hedge write
            // window equal to one leg's proof allocation (750 ms).
            self.budget.write_until - self.allowance - 2 * self.standby
        } else {
            self.budget.write_until
        }
    }
    pub fn now(&self) -> u64 {
        self.now_ms.saturating_add(
            ShutdownBudget::mono_now()
                .saturating_duration_since(self.start)
                .as_millis() as u64,
        )
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Return the actual executed delta and whether a lost reply had to be resolved.
    pub(super) async fn stop_order(
        &mut self,
        order: StopOrder,
        before: [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
    ) -> Result<(Decimal, bool)> {
        let now = pass.now();
        let deadline = pass.send_deadline();
        ensure!(
            ShutdownBudget::mono_now() < deadline,
            "shutdown dispatch deadline"
        );
        ensure!(
            !self.shutdown_state.journal_error && !self.shutdown_state.unverified,
            "unverified shutdown dispatch"
        );
        // Recheck before each IOC, including a dependent hedge and residual.
        self.check_shutdown_intents()?;
        let req = VenueOrderReq {
            client_order_id: self.allocate_id(order.leg, OrderPurpose::Shutdown)?,
            is_buy: order.limits.is_buy,
            qty: order.limits.total_qty,
            limit_price: order.px,
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        };
        let port: &dyn VenuePort = match order.leg {
            LegRole::Primary => &self.primary,
            LegRole::Hedge => &self.hedge,
        };
        if self
            .journal
            .as_ref()
            .is_some_and(|j| j.is_unresolved(&req.client_order_id))
        {
            self.shutdown_state.journal_error = true;
            bail!("shutdown order identity already pending")
        }
        let mut local_pre_send_abort = false;
        let mut abort_reason = "shutdown_order_or_quote_expired_before_send";
        let mut pending_persisted = false;
        let venue = port.spec().venue;
        // Every unpaired HL reduction competes for the same sweep reserve,
        // including the primary in an unrelated slot after an Arcus fence.
        let check_excess = || {
            if !pass.paired {
                pass.budget.admit_locked_excess(venue, false)?;
            }
            Ok::<(), anyhow::Error>(())
        };
        // A quote or another producer can have consumed the remaining
        // headroom. Check again around the durable journal append below.
        check_excess()?;
        let trace = StopOrderTrace::new(
            pass.budget
                .e4_slot
                .filter(|_| venue == VenueKind::Arcus || venue.is_hyperliquid_family()),
            order.leg == LegRole::Hedge,
            venue == VenueKind::Arcus,
        );
        let mut observation = dispatch::ShutdownEvidence {
            trace: &trace,
            prepared: None,
            reported_average: None,
            reported_fill: rust_decimal::Decimal::ZERO,
            inconsistent: false,
            limited: false,
        };
        let journal = &mut self.journal;
        let state = &mut self.shutdown_state;
        let submit = dispatch::submit_observed(
            port,
            &req,
            now,
            true,
            |record| {
                let check_fresh = |phase: &str| {
                    ensure!(
                        ShutdownBudget::mono_now() < deadline && pass.now() <= order.valid_until_ms,
                        "shutdown order or quote expired {phase}"
                    );
                    Ok(())
                };
                if let aleph_exec::journal::ExecutionJournalRecord::IntentPendingCreate {
                    price,
                    ..
                } = &record
                {
                    // Some ports apply native precision after the generic tick check.
                    if let Err(err) = price
                        .parse::<Decimal>()
                        .map_err(anyhow::Error::from)
                        .and_then(|px| order.check_price(px))
                        .and_then(|()| check_excess())
                        .and_then(|()| check_fresh("before journal"))
                    {
                        local_pre_send_abort = true;
                        return Err(anyhow::Error::new(LocalPreSendAbort(err)));
                    }
                }
                if let Some(j) = journal
                    && let Err(err) = j.append(&record)
                {
                    state.journal_error = true;
                    return Err(err);
                }
                if matches!(
                    record,
                    aleph_exec::journal::ExecutionJournalRecord::IntentPendingCreate { .. }
                ) {
                    pending_persisted = true;
                    let headroom = check_excess();
                    if headroom.is_err() {
                        abort_reason = "shutdown_excess_headroom_lost_before_send";
                    }
                    if let Err(err) = headroom.and_then(|()| check_fresh("before send")) {
                        // Do NOT write IntentCancelledLocally until submit_observed returns
                        // our exact sentinel, so a buggy port that ignores before_send Err
                        // can never cancel an actually-transmitted order on disk.
                        local_pre_send_abort = true;
                        return Err(anyhow::Error::new(LocalPreSendAbort(err)));
                    }
                    if journal
                        .as_ref()
                        .is_some_and(|j| j.is_unresolved(&req.client_order_id))
                    {
                        trace.arm();
                    }
                }
                Ok(())
            },
            Some(&mut observation),
        );
        let submit_start = Instant::now();
        let result = tokio::time::timeout_at(deadline.into(), trace.scope(submit)).await;
        let submit_end = Instant::now();
        let sign = if req.is_buy {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        let limited = trace.saw_arcus_limit()
            || observation.limited
            || matches!(&result, Ok(Err(e)) if looks_like_rate_limit(&verification_error(e)));
        if limited {
            pass.budget.rate_limited(venue);
            if observation.inconsistent && observation.prepared.is_some() {
                trace.gap(ReceiptGap::Limited);
            }
        }
        let mut clean_pre_send_abort = local_pre_send_abort
            && matches!(&result, Ok(Err(err)) if err.chain().any(|e| e.is::<LocalPreSendAbort>()))
            && observation.prepared.is_none()
            && !self.shutdown_state.journal_error;
        if clean_pre_send_abort
            && pending_persisted
            && let Some(j) = self.journal.as_mut()
            && (j
                .append(
                    &aleph_exec::journal::ExecutionJournalRecord::IntentCancelledLocally {
                        client_id: req.client_order_id.clone(),
                        reason: abort_reason.to_owned(),
                        journal_ns: JournalNs(pass.now().saturating_mul(1_000_000)),
                    },
                )
                .is_err()
                || j.is_unresolved(&req.client_order_id))
        {
            self.shutdown_state.journal_error = true;
            clean_pre_send_abort = false;
        }
        pass.sent |= observation.prepared.is_some()
            || (observation.inconsistent && !clean_pre_send_abort)
            || self.shutdown_state.journal_error;
        if clean_pre_send_abort && let Ok(Err(err)) = result {
            return Err(err);
        }
        ensure!(
            !self.shutdown_state.journal_error && !observation.inconsistent,
            "shutdown dispatch evidence inconsistent"
        );
        let expired = result.is_err();
        let ack = match result {
            Ok(Ok(r))
                if !limited
                    && !matches!(
                        r.status,
                        VenueOrderStatus::Resting | VenueOrderStatus::UncertainTimeout
                    ) =>
            {
                pass.allow_residual &= r
                    .exchange_order_id
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    && matches!(r.reason.as_deref(), None | Some("partial_fill"))
                    && self
                        .journal
                        .as_ref()
                        .is_some_and(|j| j.unresolved_count() == 0);
                if self
                    .journal
                    .as_ref()
                    .is_some_and(|j| !j.is_unresolved(&req.client_order_id))
                {
                    trace.terminal(req.qty, r.filled_qty, false);
                }
                return Ok((r.filled_qty * sign, false));
            }
            Ok(Ok(r)) => Some(r),
            _ => None,
        };
        let Some((wire, market)) = observation.prepared else {
            bail!("shutdown failed before send")
        };
        pass.allow_residual = false;
        trace.gap(if limited {
            ReceiptGap::Limited
        } else if expired {
            ReceiptGap::Deadline
        } else {
            ReceiptGap::Unknown
        });
        let uncertain_ms = pass.now();
        tracing::warn!(pair_id=%self.cfg.pair_id,leg=order.leg.as_str(),uncertain_ms,"pair_basis_shutdown_receipt_unknown");
        if limited {
            // AE43 is closed. A received limit may be on the placement or
            // a receipt read. Never label it a placement based on this flag.
            if venue == VenueKind::Arcus
                && trace.saw_arcus_limit()
                && self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.is_unresolved(&wire.client_order_id))
            {
                let query = FencedIoc {
                    wire,
                    market,
                    oid: ack.and_then(|a| a.exchange_order_id),
                    submission: submit_start..=submit_end,
                    reported_average: observation.reported_average,
                    reported_fill: observation.reported_fill,
                };
                let seen = port.observe_fenced_ioc(&query);
                self.shutdown_state.fenced = Some(Box::new((order.leg, query, seen)));
            }
            bail!("shutdown submission rate limited");
        }
        let oid = ack.as_ref().and_then(|r| r.exchange_order_id.as_deref());

        // Preserve a separate header latch even if the probe times out.
        // Only a matching direct receipt can carry the placement binding.
        let lookup = trace.recovery_latch(oid.is_some());
        let mut conflict = None;
        let confirmed = pass
            .budget
            .probe(
                &mut pass.allowance,
                Reads::lookup(venue, oid.is_some())?,
                lookup.scope(async {
                    let RecoveryLookup::Terminal(res) = port
                        .shutdown_lookup(
                            &wire,
                            oid,
                            market,
                            JournalNs(now.saturating_mul(1_000_000)),
                        )
                        .await
                        .inspect_err(|err| {
                            if dispatch::arcus_lineage_error(venue, err) {
                                conflict = Some(aleph_exec::journal::ExecutionJournalRecord::pair_basis_conflict(
                                    &wire.client_order_id, None, JournalNs(uncertain_ms.saturating_mul(1_000_000)),
                                ));
                            }
                        })?
                    else {
                        bail!("shutdown order lacks positive terminal evidence")
                    };
                    conflict = dispatch::shutdown_conflict(
                        &wire,
                        oid,
                        &res,
                        ack.as_ref().map_or(Decimal::ZERO, |r| r.filled_qty),
                        uncertain_ms,
                    );
                    ensure!(
                        !res.reason.as_deref().is_some_and(looks_like_rate_limit),
                        "shutdown lookup rate limited"
                    );
                    // A missing initial ID requires an exact positive history
                    // match. Two absent IDs cannot establish native identity.
                    ensure!(
                        venue != VenueKind::Arcus
                            || res
                                .exchange_order_id
                                .as_deref()
                                .is_some_and(|id| !id.trim().is_empty()),
                        "shutdown Arcus lookup missing native order ID"
                    );
                    ensure!(
                        conflict.is_none() && dispatch::terminal_matches(&wire, oid, &res),
                        "contradictory shutdown terminal"
                    );
                    Ok(res)
                }),
            )
            .await;
        if let Some(record) = conflict
            && let Some(j) = self.journal.as_mut()
            && j.append(&record).is_err()
        {
            self.shutdown_state.journal_error = true;
        }
        if lookup.saw_arcus_limit() {
            pass.budget.rate_limited(venue);
            bail!("shutdown lookup rate limited");
        }
        let confirmed = confirmed?;
        // Terminal evidence survives a delayed or contradictory account snapshot.
        if let Some(j) = self.journal.as_ref() {
            ensure!(
                j.is_unresolved(&wire.client_order_id),
                "shutdown identity no longer pending"
            );
            if self.journal_terminal(&confirmed, pass.now()).is_err()
                || self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.is_unresolved(&wire.client_order_id))
            {
                self.shutdown_state.journal_error = true;
                bail!("shutdown terminal append failed")
            }
            trace.terminal(wire.qty, confirmed.filled_qty, true);
        }

        tracing::info!(pair_id=%self.cfg.pair_id,leg=order.leg.as_str(),uncertain_ms,confirmed_ms=pass.now(),"pair_basis_shutdown_terminal_proven");
        let [Some(mut p), Some(mut h)] = before else {
            bail!("missing pre-dispatch position evidence")
        };
        let delta = confirmed.filled_qty * sign;
        match order.leg {
            LegRole::Primary => p += delta,
            LegRole::Hedge => h += delta,
        }
        for attempt in 0..2 {
            let (a, b) = self.fresh_stop_positions(pass).await?;
            if a == p && b == h {
                break;
            }
            let delayed = match order.leg {
                LegRole::Primary => a == p - delta && b == h,
                LegRole::Hedge => a == p && b == h - delta,
            };
            ensure!(
                attempt == 0 && delayed,
                "shutdown positions disagree with terminal"
            );
        }
        Ok((confirmed.filled_qty * sign, true))
    }

    /// Require a new common fence, exact source timestamps and no open orders.
    pub(super) async fn fresh_stop_positions(
        &self,
        pass: &mut StopPass<'_>,
    ) -> Result<(Decimal, Decimal)> {
        let (vp, vh) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        let cost = Reads::round(vp, vh)?;
        let round = fresh_monotonic_fence(pass.budget.last_fence);
        pass.budget.last_fence = Some(round);
        let ts = pass.now();
        let polled = std::sync::atomic::AtomicBool::new(false);
        let (a, b) = pass
            .budget
            .probe(&mut pass.allowance, cost, async {
                polled.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(super::SweepFences::read_pair(
                    vp,
                    vh,
                    self.primary.shutdown_position(ts, round),
                    self.hedge.shutdown_position(ts, round),
                )
                .await)
            })
            .await
            .inspect_err(|_| {
                // Only fence both domains if the join actually started; a pre-start
                // probe refusal cannot have dropped an in-flight 429 from either leg.
                if polled.load(std::sync::atomic::Ordering::Relaxed) {
                    pass.budget.rate_limited(vp);
                    pass.budget.rate_limited(vh);
                }
            })?;
        let a = pass.budget.checked_read(vp, a);
        let b = pass.budget.checked_read(vh, b);
        let ((t1, a), (t2, b)) = (a?, b?);
        let now = pass.now();
        ensure!(
            t1.min(t2) >= ts && t1.max(t2) <= now,
            "shutdown account proof stale"
        );
        Ok((a, b))
    }
}
