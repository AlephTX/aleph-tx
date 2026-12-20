//! Stop-only evidence and shared deadlines. A timeout never proves zero fill.
use super::super::leg2::slices::{SlicePlanRequest, is_slice_venue_legal};
use super::{PairBasisCoordinator, fresh_monotonic_fence};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, RecoveryLookup, VenueOrderReq, VenueOrderStatus, VenuePort,
    looks_like_rate_limit, verification_error,
};
use crate::strategy::pair_basis::{dispatch, ids::OrderPurpose};
use aleph_domain::JournalNs;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(in crate::strategy::pair_basis::exec) struct StopState {
    pub(super) unverified: bool,
    pub(super) journal_error: bool,
}

use super::budget::{Reads, ShutdownBudget};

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
        self.now_ms
            .saturating_add(self.start.elapsed().as_millis() as u64)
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
        ensure!(Instant::now() < deadline, "shutdown dispatch deadline");
        ensure!(
            !self.shutdown_state.journal_error && !self.shutdown_state.unverified,
            "unverified shutdown dispatch"
        );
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
        let mut observation = dispatch::ShutdownEvidence::default();
        let journal = &mut self.journal;
        let state = &mut self.shutdown_state;
        let result = tokio::time::timeout_at(
            deadline.into(),
            dispatch::submit_observed(
                port,
                &req,
                now,
                true,
                |record| {
                    if let aleph_exec::journal::ExecutionJournalRecord::IntentPendingCreate {
                        price,
                        ..
                    } = &record
                    {
                        // Some ports apply native precision after the generic tick check.
                        order.check_price(price.parse::<Decimal>()?)?;
                        ensure!(
                            Instant::now() < deadline && pass.now() <= order.valid_until_ms,
                            "shutdown order or quote expired before journal"
                        );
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
                        ensure!(
                            Instant::now() < deadline && pass.now() <= order.valid_until_ms,
                            "shutdown order or quote expired before send"
                        );
                    }
                    Ok(())
                },
                Some(&mut observation),
            ),
        )
        .await;
        let sign = if req.is_buy {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        pass.sent |=
            observation.prepared.is_some() || observation.inconsistent || state.journal_error;
        ensure!(
            !state.journal_error && !observation.inconsistent,
            "shutdown dispatch evidence inconsistent"
        );
        let venue = port.spec().venue;
        let limited = match &result {
            Ok(Err(e)) => looks_like_rate_limit(&verification_error(e)),
            Ok(Ok(r)) => r.reason.as_deref().is_some_and(looks_like_rate_limit),
            _ => false,
        };
        if limited {
            pass.budget.rate_limited(venue);
        }
        let ack = match result {
            Ok(Ok(r))
                if !matches!(
                    r.status,
                    VenueOrderStatus::Resting | VenueOrderStatus::UncertainTimeout
                ) =>
            {
                return Ok((r.filled_qty * sign, false));
            }
            Ok(Ok(r)) => Some(r),
            _ => None,
        };
        let Some((wire, market)) = observation.prepared else {
            bail!("shutdown failed before send")
        };
        let uncertain_ms = pass.now();
        tracing::warn!(pair_id=%self.cfg.pair_id,leg=order.leg.as_str(),uncertain_ms,"pair_basis_shutdown_receipt_unknown");
        let oid = ack.as_ref().and_then(|r| r.exchange_order_id.as_deref());

        let start = pass.start;
        let base = pass.now_ms;
        let clock = || base.saturating_add(start.elapsed().as_millis() as u64);
        let confirmed = pass
            .budget
            .probe(
                &mut pass.allowance,
                Reads::lookup(venue, oid.is_some())?,
                async {
                    let RecoveryLookup::Terminal(res) = port
                        .shutdown_lookup(
                            &wire,
                            oid,
                            market,
                            JournalNs(now.saturating_mul(1_000_000)),
                        )
                        .await?
                    else {
                        bail!("shutdown order lacks positive terminal evidence")
                    };
                    ensure!(
                        dispatch::terminal_matches(&wire, oid, &res)
                            && ack.as_ref().is_none_or(|r| r.filled_qty <= res.filled_qty),
                        "contradictory shutdown terminal"
                    );
                    Ok(res)
                },
            )
            .await?;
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
        let (vp, vh) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        let cost = Reads::round(vp, vh)?;
        for attempt in 0..2 {
            let round = fresh_monotonic_fence(pass.budget.last_fence);
            pass.budget.last_fence = Some(round);
            let ts = clock();
            let (a, b) = pass
                .budget
                .probe(&mut pass.allowance, cost, async {
                    Ok(tokio::join!(
                        self.primary.shutdown_position(ts, round),
                        self.hedge.shutdown_position(ts, round)
                    ))
                })
                .await
                .inspect_err(|_| {
                    // A timed-out join can drop an already-completed 429
                    // from either leg. Neither domain is safe for a new pair.
                    pass.budget.rate_limited(vp);
                    pass.budget.rate_limited(vh);
                })?;
            let a = pass.budget.checked_read(vp, a);
            let b = pass.budget.checked_read(vh, b);
            let ((t1, a), (t2, b)) = (a?, b?);
            let now = clock();
            ensure!(
                t1.min(t2) >= ts && t1.max(t2) <= now,
                "shutdown account proof stale"
            );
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
}
