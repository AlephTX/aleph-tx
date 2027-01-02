//! Hedge-preserving graceful shutdown flatten for [`PairBasisCoordinator`].
//!
//! Guarantees that a single-venue outage, book fetch failure, or pre-send rejection during
//! shutdown NEVER closes the healthy leg of an active opposite-sign hedge and manufactures naked
//! directional exposure on the unreachable venue.

use super::{
    PairBasisCoordinator, ShutdownBudget, SweepFences,
    proof::{StopOrder, StopPass},
};
use crate::order_budget::rest_load::StopOrderTrace;
use crate::runtime::venue_port::{LegRole, VenueAccountState, VenueKind, VenuePort};
use crate::strategy::basis_core::NormalizedLegBook;
use std::time::Instant;

use crate::strategy::pair_basis::{dispatch, floor_stop_qty, protective_unwind_price};

use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;

#[path = "pair_basis_shutdown_matched.rs"]
mod matched;

pub(crate) const MIN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

#[derive(Clone, Copy)]
struct LegPlan {
    buy: bool,
    qty: Decimal,
    px: Decimal,
    source_ms: u64,
    valid_until_ms: u64,
}

async fn fetch_shutdown_book<V: VenuePort>(
    port: &V,
    base_now_ms: u64,
) -> Result<NormalizedLegBook> {
    let started = ShutdownBudget::mono_now();
    let read = crate::runtime::venue_port::live::fetch_book_paced_with_clock(port, || {
        let elapsed_ms = u64::try_from(
            ShutdownBudget::mono_now()
                .saturating_duration_since(started)
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        base_now_ms.saturating_add(elapsed_ms)
    });
    // Book reads are not placements. Preserve a physical Arcus limit even
    // if the response body stalls until the outer dispatch deadline.
    let watch = StopOrderTrace::new(None, false, port.spec().venue == VenueKind::Arcus);
    let mut read = std::pin::pin!(watch.scope(read));
    std::future::poll_fn(|cx| {
        let result = read.as_mut().poll(cx);
        if watch.saw_arcus_limit() {
            std::task::Poll::Ready(Err(anyhow::anyhow!("shutdown book rate limited")))
        } else {
            result
        }
    })
    .await
}

async fn paired_book<V: VenuePort>(
    port: &V,
    now_ms: u64,
    deadline: Instant,
) -> Result<NormalizedLegBook> {
    tokio::time::timeout_at(deadline.into(), fetch_shutdown_book(port, now_ms))
        .await
        .context("shutdown paired book deadline")?
}

/// Maximum `reduce_only` quantity to flatten on `healthy_pos` without breaking an active
/// opposite-sign hedge against `other_pos` (which remains open on the opposing leg).
pub(crate) fn safe_single_leg_flatten_qty(healthy_pos: Decimal, other_pos: Decimal) -> Decimal {
    if healthy_pos.is_zero() {
        return Decimal::ZERO;
    }
    if !other_pos.is_zero() && healthy_pos.is_sign_positive() != other_pos.is_sign_positive() {
        // A checked Decimal subtraction may still round. Never consume the
        // protected remainder if it is lost at the healthy leg's precision.
        let held = healthy_pos.abs();
        let protected = other_pos.abs();
        held.checked_sub(protected)
            .filter(|&qty| qty > Decimal::ZERO && held.checked_sub(qty) == Some(protected))
            .unwrap_or(Decimal::ZERO)
    } else {
        healthy_pos.abs()
    }
}

// Read failure, failed cancellation, stale observation and resting orders
// have the same consequence: there is no usable position for this leg.
fn checked_position(st: &VenueAccountState, round_ms: u64, now_ms: u64) -> Option<Decimal> {
    (st.is_authoritative
        && st.open_orders_count == 0
        && st.observed_at_ms != 0
        && (round_ms..=now_ms).contains(&st.observed_at_ms))
    .then_some(st.position_qty)
}

#[derive(Clone, Copy, PartialEq)]
enum InitialLegPrep {
    Flat,
    NeedsCancel(Option<Decimal>),
    Unsafe,
}

async fn prep_leg_initial<V: VenuePort>(
    port: &V,
    local_open: bool,
    now_ms: u64,
    init_fence: Instant,
    fences: &SweepFences,
) -> InitialLegPrep {
    if local_open {
        return InitialLegPrep::NeedsCancel(None);
    }
    let Ok(st) = fences
        .run(
            port.spec().venue,
            port.fetch_account_since(now_ms, init_fence),
        )
        .await
    else {
        return InitialLegPrep::Unsafe;
    };
    if !st.is_authoritative || st.observed_at_ms != now_ms || now_ms == 0 {
        InitialLegPrep::Unsafe
    } else if st.position_qty.is_zero() && st.open_orders_count == 0 {
        InitialLegPrep::Flat
    } else {
        InitialLegPrep::NeedsCancel(Some(st.position_qty))
    }
}

async fn prep_both_legs_for_shutdown<P: VenuePort, H: VenuePort>(
    primary: &P,
    hedge: &H,
    p_local_open: bool,
    h_local_open: bool,
    now_ms: u64,
    prev_fence: Option<Instant>,
    fences: &SweepFences,
) -> (Option<Decimal>, Option<Decimal>, Instant) {
    use InitialLegPrep::{Flat, NeedsCancel, Unsafe};
    let start = ShutdownBudget::mono_now();
    let init_fence = super::fresh_monotonic_fence(prev_fence);
    let (p, h) = tokio::join!(
        prep_leg_initial(primary, p_local_open, now_ms, init_fence, fences),
        prep_leg_initial(hedge, h_local_open, now_ms, init_fence, fences),
    );
    if (p, h) == (Flat, Flat) {
        return (Some(Decimal::ZERO), Some(Decimal::ZERO), init_fence);
    }
    let (pc, hc) = tokio::join!(
        async {
            !matches!(p, NeedsCancel(_))
                || fences
                    .run(primary.spec().venue, primary.cancel_all())
                    .await
                    .is_ok()
        },
        async {
            !matches!(h, NeedsCancel(_))
                || fences
                    .run(hedge.spec().venue, hedge.cancel_all())
                    .await
                    .is_ok()
        },
    );
    let post = super::fresh_monotonic_fence(Some(init_fence));
    // Even a leg previously observed flat must be read after its peer's
    // cancel. A cancel acknowledgement alone does not establish finality.
    let ts = now_ms.saturating_add(
        ShutdownBudget::mono_now()
            .saturating_duration_since(start)
            .as_millis() as u64,
    );
    // A failed peer must not prevent verifying an independently
    // attempted cancellation. Never retry an unavailable or fenced leg.
    let (pa, ha) = tokio::join!(
        async {
            ensure!(pc && p != Unsafe, "primary preparation failed");
            fences
                .run(primary.spec().venue, primary.fetch_account_since(ts, post))
                .await
        },
        async {
            ensure!(hc && h != Unsafe, "hedge preparation failed");
            fences
                .run(hedge.spec().venue, hedge.fetch_account_since(ts, post))
                .await
        },
    );
    let checked = |initial, result: Result<VenueAccountState>| {
        let qty = checked_position(&result.ok()?, ts, ts)?;
        // On a cold start the initial discovery is real evidence too.
        // An unexplained change across cancellation is not an excess.
        match initial {
            Flat if !qty.is_zero() => None,
            NeedsCancel(Some(prior)) if qty != prior => None,
            Unsafe => None,
            _ => Some(qty),
        }
    };
    (checked(p, pa), checked(h, ha), post)
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(crate) fn shutdown_dispatched(&self) -> bool {
        self.shutdown_state.dispatched
    }

    /// Gracefully flatten open non-halted live legs using ONE journaled `reduce_only` IOC order
    /// per leg before [`Self::verify_clean_shutdown`].
    ///
    /// Never fires orders in `dry_run`, never auto-flattens an already-halted uncertain slot
    /// (operator must run explicit `--portfolio-flatten-once`), never skips authoritative venue
    /// queries merely because local inventory reads zero, preserves intact opposite-sign hedges
    /// when the opposing venue is unreachable before dispatch, and requires proof before sizing
    /// a dependent hedge after an ambiguous submission.
    pub async fn flatten_for_shutdown(&mut self, now_ms: u64) -> Result<()> {
        self.flatten_for_shutdown_in(now_ms, &mut ShutdownBudget::new(ShutdownBudget::mono_now()))
            .await
    }

    pub(crate) async fn flatten_for_shutdown_in(
        &mut self,
        now_ms: u64,
        budget: &mut ShutdownBudget,
    ) -> Result<()> {
        if self.shutdown_flatten_blocked() {
            return Ok(());
        }
        let p_local_open = !self.core.inv_primary().is_zero();
        let h_local_open = !self.core.inv_hedge().is_zero();
        let start = ShutdownBudget::mono_now();
        if start >= budget.write_until {
            self.shutdown_state.unverified = true;
            self.halt_uncertain();
            bail!("single pair shutdown prepare deadline");
        }
        let prev_fence = budget.last_fence;
        let fences = SweepFences::for_preparation(budget);
        let prep = prep_both_legs_for_shutdown(
            &self.primary,
            &self.hedge,
            p_local_open,
            h_local_open,
            now_ms,
            prev_fence,
            &fences,
        );
        let prepared = tokio::time::timeout_at(budget.write_until.into(), prep).await;
        // A stalled sibling must not erase the other leg's limit.
        fences.apply(budget);
        let Ok((p_prep, h_prep, prep_fence)) = prepared else {
            self.shutdown_state.unverified = true;
            self.halt_uncertain();
            bail!("single pair shutdown prepare timeout");
        };
        budget.last_fence = Some(budget.last_fence.map_or(prep_fence, |f| f.max(prep_fence)));
        let now_ms = now_ms.saturating_add(
            ShutdownBudget::mono_now()
                .saturating_duration_since(start)
                .as_millis() as u64,
        );
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep, budget, false)
            .await
            .1
    }

    /// Flatten open non-halted live legs using pre-fetched coalesced shutdown cancel & account
    /// results, returning `(dispatched_any_order, result)` so portfolio shutdown can avoid a
    /// redundant second cancel/account sweep when zero flatten orders were submitted.
    pub async fn flatten_prepared_for_shutdown(
        &mut self,
        now_ms: u64,
        cancels: &(Result<usize>, Result<usize>),
        accts: &(Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> (bool, Result<()>) {
        self.flatten_prepared_in(
            now_ms,
            cancels,
            accts,
            &mut ShutdownBudget::new(ShutdownBudget::mono_now()),
        )
        .await
    }

    pub(crate) async fn flatten_prepared_in(
        &mut self,
        now_ms: u64,
        cancels: &(Result<usize>, Result<usize>),
        accts: &(Result<VenueAccountState>, Result<VenueAccountState>),
        budget: &mut ShutdownBudget,
    ) -> (bool, Result<()>) {
        self.flatten_prepared_round(None, now_ms, now_ms, cancels, accts, budget)
            .await
    }

    pub(crate) async fn flatten_prepared_round(
        &mut self,
        round_fence: Option<Instant>,
        round_ms: u64,
        now_ms: u64,
        cancels: &(Result<usize>, Result<usize>),
        accts: &(Result<VenueAccountState>, Result<VenueAccountState>),
        budget: &mut ShutdownBudget,
    ) -> (bool, Result<()>) {
        if self.shutdown_flatten_blocked() {
            return (false, Ok(()));
        }
        budget.observe_initial_leg(self.cfg.primary.venue, &cancels.0, &accts.0);
        budget.observe_initial_leg(self.cfg.hedge.venue, &cancels.1, &accts.1);
        let prep = |cancel: &Result<usize>, acct: &Result<VenueAccountState>| {
            cancel.as_ref().ok()?;
            checked_position(acct.as_ref().ok()?, round_ms, now_ms)
        };
        let p_prep = prep(&cancels.0, &accts.0);
        let h_prep = prep(&cancels.1, &accts.1);
        // Only the real post-cancel sweep can finish an interrupted held
        // second read. No extra request or extension of the write window.
        if let (Some(fence), (Ok(0), Ok(0)), (Ok(p), Ok(h))) = (round_fence, cancels, accts)
            && p_prep.is_some()
            && h_prep.is_some()
            && !budget.is_rate_limited(self.cfg.primary.venue)
            && !budget.is_rate_limited(self.cfg.hedge.venue)
            && !self.shutdown_state.dispatched
            && !self.shutdown_state.unverified
            && !self.shutdown_state.journal_error
            && ShutdownBudget::mono_now() < budget.write_until
            && let Err(error) = self.finish_deferred_held_read(fence, round_ms, now_ms, *p, *h)
        {
            self.halt_uncertain();
            return (false, Err(error));
        }
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep, budget, true)
            .await
    }

    fn plan_shutdown_leg(
        &self,
        leg: LegRole,
        pos: Decimal,
        target_qty: Decimal,
        book_res: Result<NormalizedLegBook>,
        slip: f64,
        pass: &mut StopPass<'_>,
    ) -> Result<Option<LegPlan>> {
        let book = pass
            .budget
            .checked_read(self.leg_spec(leg).venue, book_res)?;
        if target_qty.is_zero() {
            return Ok(None);
        }
        let step = match leg {
            LegRole::Primary => self.cfg.primary.step_size,
            LegRole::Hedge => self.cfg.hedge.step_size,
        };
        if pos.abs() < step {
            bail!("{} nonzero residual below reduction step", leg.as_str());
        }
        if target_qty < step {
            bail!("{} unhedged excess below reduction step", leg.as_str());
        }
        let qty = floor_stop_qty(target_qty, step)?;
        if qty <= Decimal::ZERO {
            return Ok(None);
        }
        let cfg = self.core.config();
        let now = pass.now();
        let (problem, age) = match leg {
            LegRole::Primary => (
                cfg.primary_book_problem(now, &book),
                cfg.max_primary_book_age_ms,
            ),
            LegRole::Hedge => (
                cfg.hedge_book_problem(now, &book),
                cfg.max_hedge_book_age_ms,
            ),
        };
        if let Some(reason) = problem {
            bail!("invalid shutdown quote: {reason}");
        }
        // Once admitted, the earlier of the receipt and skew-adjusted
        // source expiries bounds the price through the before-send callback.
        let valid_until_ms = book
            .receipt_ms
            .min(book.source_ms.saturating_add(cfg.max_venue_clock_skew_ms))
            .saturating_add(age);
        let buy = pos < Decimal::ZERO;
        Ok(Some(LegPlan {
            buy,
            qty,
            px: protective_unwind_price(&book, buy, slip)?,
            source_ms: book.source_ms,
            valid_until_ms,
        }))
    }

    async fn flatten_with_prepared_positions(
        &mut self,
        now_ms: u64,
        p_prep: Option<Decimal>,
        h_prep: Option<Decimal>,
        budget: &mut ShutdownBudget,
        prepared: bool,
    ) -> (bool, Result<()>) {
        let (Some(p), Some(h)) = (p_prep, h_prep) else {
            self.halt_uncertain();
            return (
                false,
                Err(anyhow::anyhow!(
                    "shutdown requires two current authoritative positions, completed cancels and no open orders"
                )),
            );
        };
        // A single runner can stop during a failed periodic read while
        // continuously flat. This new fenced read completes only that
        // read-only check. It cannot clear an imbalance, in-flight flag
        // or journal intent. Final clean verification still has its own round.
        if !prepared
            && self.pending_reconcile_verification
            && !self.pending_position_confirmation
            && !self.core.in_flight()
            && self.core.inv_primary().is_zero()
            && self.core.inv_hedge().is_zero()
            && p.is_zero()
            && h.is_zero()
            && self
                .journal
                .as_ref()
                .is_some_and(|j| j.unresolved_count() == 0)
        {
            self.pending_reconcile_verification = false;
        }
        if let Err(err) = self.check_shutdown_intents() {
            self.halt_uncertain();
            return (false, Err(err));
        }
        let mut positions = [Some(p), Some(h)];
        let mut pass = StopPass {
            allowance: budget.begin_slot(),
            budget,
            now_ms,
            start: ShutdownBudget::mono_now(),
            sent: false,
            paired: false,
            allow_residual: prepared
                && self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.unresolved_count() == 0),
            standby: std::time::Duration::ZERO,
        };
        let deadline = pass.budget.write_until;
        let result = if ShutdownBudget::mono_now() >= deadline {
            Err(anyhow::anyhow!("shutdown dispatch deadline"))
        } else {
            tokio::time::timeout_at(deadline.into(), async {
                let local = (self.core.inv_primary(), self.core.inv_hedge());
                // Do not infer a new excess from a transient one-sided zero.
                // A single-pair cold start has already performed initial
                // discovery and a common post-cancel read.
                let held = !local.0.is_zero() || !local.1.is_zero();
                if (held || prepared && p != -h) && local != (p, h) {
                    self.pending_position_confirmation = true;
                    ensure!(
                        self.fresh_stop_positions(&mut pass).await? == (p, h),
                        "shutdown position confirmation disagrees"
                    );
                    self.pending_position_confirmation = false;
                }
                self.reduce_prepared(&mut positions, &mut pass).await
            })
            .await
            .unwrap_or_else(|_| {
                // The in-flight future may already have crossed before_send. Never reuse its pre-write snapshot.
                // An interrupted inventory confirmation precedes any submit.
                pass.sent = !self.pending_position_confirmation;
                self.shutdown_state.unverified = true;
                Err(anyhow::anyhow!("shutdown dispatch deadline"))
            })
        };
        self.shutdown_state.dispatched |= pass.sent;
        if pass.sent && self.shutdown_state.unverified {
            pass.budget.leave_unresolved(pass.allowance + pass.standby);
        }
        // Preserve the last confirmed quantities even if an IOC loses its
        // receipt. Only proven deltas update positions. This is not a
        // clean-shutdown proof and cannot clear a pending journal intent.
        if !self.has_pending_position_confirmation()
            && let [Some(p), Some(h)] = positions
        {
            self.core.reconcile_positions(p, h, 0, 0, pass.now());
        }
        if result.is_err() {
            self.halt_uncertain();
        }
        (pass.sent, result)
    }

    fn checked_stop_plan(
        &self,
        leg: LegRole,
        pos: Decimal,
        plan: LegPlan,
        locked_primary: Option<Decimal>,
    ) -> Result<StopOrder> {
        let LegPlan {
            buy,
            qty,
            px,
            valid_until_ms,
            ..
        } = plan;
        let px = self
            .quantize_leg_limit_price(leg, px, buy)
            .context("invalid shutdown tick")?;
        dispatch::check_shutdown_limit(buy, plan.px, px)?;
        let mut req = self.build_slice_plan_request(leg, qty, pos, buy, true, px, Decimal::ONE);
        let depeg = if self.audit.requires_cross_stablecoin_peg {
            Decimal::try_from(self.cfg.cross_stablecoin_max_depeg_bps)?
                .checked_div(Decimal::from(10_000))
                .context("invalid shutdown FX band")?
        } else {
            Decimal::ZERO
        };
        // A locked Arcus position must remain fully hedged. Only shrink an
        // independently confirmed excess on the healthy venue. One IOC at
        // most, with both the normal checks and the final wire-price check.
        if let Some(locked) = locked_primary {
            let cap = Decimal::try_from(req.max_order_usd)?;
            let upper = px
                .checked_mul(Decimal::ONE + depeg)
                .context("shutdown USD cap overflow")?;
            if qty.checked_mul(upper).context("shutdown excess overflow")? > cap {
                let max_qty = cap.checked_div(upper).context("invalid shutdown cap")?;
                let clipped = floor_stop_qty(max_qty, req.step_size)?;
                ensure!(
                    clipped > Decimal::ZERO
                        && clipped < qty
                        && clipped <= safe_single_leg_flatten_qty(pos, locked),
                    "invalid capped shutdown excess"
                );
                req.total_qty = clipped;
            }
        }
        let order = StopOrder {
            leg,
            px,
            limits: req,
            depeg,
            valid_until_ms,
        };
        order.check_price(px)?;
        Ok(order)
    }

    async fn send_reduction(
        &mut self,
        leg: LegRole,
        plan: LegPlan,
        positions: &mut [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
    ) -> Result<(bool, bool)> {
        // Covers excess-only, unmatched positions and a sibling book read
        // that fenced the same family after both quotes were requested.
        ensure!(
            !pass.budget.write_fenced(self.leg_spec(leg).venue),
            "shutdown reduction venue fenced"
        );
        let idx = usize::from(leg == LegRole::Hedge);
        let pos = positions[idx].context("missing shutdown position")?;
        let locked_primary = positions[0].filter(|&p| {
            !pass.paired
                && leg == LegRole::Hedge
                && self.cfg.primary.venue == VenueKind::Arcus
                && self.cfg.hedge.venue.is_hyperliquid_family()
                && pass.budget.write_fenced(VenueKind::Arcus)
                && !p.is_zero()
                && p.is_sign_positive() != pos.is_sign_positive()
                && (p, pos) == (self.core.inv_primary(), self.core.inv_hedge())
        });
        let order = self.checked_stop_plan(leg, pos, plan, locked_primary)?;
        let qty = order.limits.total_qty;
        let (delta, resolved) = match self.stop_order(order, *positions, pass).await {
            Ok(x) => x,
            Err(err) => {
                self.shutdown_state.unverified = true;
                self.metrics.uncertain_halts += 1;
                return Err(err);
            }
        };
        if let Some(pos) = &mut positions[idx] {
            *pos += delta;
        }
        Ok((delta.abs() == qty, resolved))
    }

    async fn reduce_excess_only(
        &mut self,
        p: Decimal,
        h: Decimal,
        positions: &mut [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
        slip: f64,
    ) -> Result<()> {
        let (leg, pos, other) = if p.abs() > h.abs() {
            (LegRole::Primary, p, h)
        } else {
            (LegRole::Hedge, h, p)
        };
        let target = safe_single_leg_flatten_qty(pos, other);
        if target.is_zero() {
            return Ok(());
        }
        let spec = self.leg_spec(leg);
        ensure!(
            !pass.budget.write_fenced(spec.venue),
            "shutdown excess venue fenced"
        );
        // The matched portion must stay open. A partial close cannot claim
        // the full-close exemption. Preserve quote capacity for later slots.
        let target = floor_stop_qty(target, spec.step_size)?;
        ensure!(
            target > Decimal::ZERO && target < pos.abs() && target >= spec.min_order_size,
            "shutdown excess below partial reduction minimum"
        );
        // Risk ordering can leave an HL/HL slot after the Arcus fence.
        // Either leg's excess then competes for the same final sweep.
        pass.budget.admit_locked_excess(spec.venue, true)?;
        let book = match leg {
            LegRole::Primary => fetch_shutdown_book(&self.primary, pass.now()).await,
            LegRole::Hedge => fetch_shutdown_book(&self.hedge, pass.now()).await,
        };
        if let Some(plan) = self.plan_shutdown_leg(leg, pos, target, book, slip, pass)? {
            self.send_reduction(leg, plan, positions, pass).await?;
        }
        Ok(())
    }

    async fn reduce_excess_with_plan(
        &mut self,
        leg: LegRole,
        pos: Decimal,
        other: Decimal,
        plan: LegPlan,
        positions: &mut [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
    ) -> Result<()> {
        let excess = safe_single_leg_flatten_qty(pos, other);
        if !excess.is_zero() {
            let qty = floor_stop_qty(excess, self.leg_spec(leg).step_size)?;
            ensure!(qty > Decimal::ZERO, "shutdown excess below reduction step");
            self.send_reduction(leg, LegPlan { qty, ..plan }, positions, pass)
                .await?;
        }
        Ok(())
    }

    async fn reduce_prepared(
        &mut self,
        positions: &mut [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
    ) -> Result<()> {
        let slip = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(MIN_FLATTEN_SLIPPAGE_BPS);
        if let [Some(p), Some(h)] = *positions
            && !p.is_zero()
            && !h.is_zero()
            && p.is_sign_positive() != h.is_sign_positive()
        {
            if let Err(err) = pass
                .budget
                .admit_pair(self.cfg.primary.venue, self.cfg.hedge.venue)
            {
                // No proof capacity: never dismantle the matched portion. If an
                // excess already exists, allow only the risk-reducing leg.
                self.reduce_excess_only(p, h, positions, pass, slip).await?;
                return Err(err);
            }
            if let super::pool::PoolAdmission::Full = self.check_stop_pool((p, h), pass).await? {
                // With a confirmed full pool and no intervening wait, preserve
                // only the existing healthy-leg excess reduction. Never use a
                // failed post-wait inventory comparison to size this order.
                let excess_venue = if p.abs() > h.abs() {
                    self.cfg.primary.venue
                } else {
                    self.cfg.hedge.venue
                };
                if !pass.budget.is_rate_limited(excess_venue) {
                    self.reduce_excess_only(p, h, positions, pass, slip).await?;
                }
                bail!("shutdown order pool unavailable")
            }
            let now = pass.now();
            // A sibling stalled until the write deadline must not discard
            // an already received 429 before the final sweep chooses its mode.
            let (pb, hb) = SweepFences::read_pair(
                self.cfg.primary.venue,
                self.cfg.hedge.venue,
                paired_book(&self.primary, now, pass.budget.write_until),
                paired_book(&self.hedge, now, pass.budget.write_until),
            )
            .await;
            let pp = self.plan_shutdown_leg(LegRole::Primary, p, p.abs(), pb, slip, pass);
            let hp = self.plan_shutdown_leg(LegRole::Hedge, h, h.abs(), hb, slip, pass);
            let primary_ready = matches!(pp, Ok(Some(_)));
            match (pp, hp) {
                (Ok(Some(primary)), Ok(Some(hedge))) => {
                    if let Err(err) = pass
                        .budget
                        .admit_pair(self.cfg.primary.venue, self.cfg.hedge.venue)
                    {
                        let (leg, pos, other, plan) = if p.abs() > h.abs() {
                            (LegRole::Primary, p, h, primary)
                        } else {
                            (LegRole::Hedge, h, p, hedge)
                        };
                        self.reduce_excess_with_plan(leg, pos, other, plan, positions, pass)
                            .await?;
                        return Err(err);
                    }
                    return self
                        .reduce_matched(primary, hedge, positions, pass, slip)
                        .await;
                }
                (Ok(Some(plan)), _) | (_, Ok(Some(plan))) => {
                    let (leg, pos, other) = if primary_ready {
                        (LegRole::Primary, p, h)
                    } else {
                        (LegRole::Hedge, h, p)
                    };
                    self.reduce_excess_with_plan(leg, pos, other, plan, positions, pass)
                        .await?;
                    bail!("opposing shutdown plan unavailable")
                }
                _ => bail!("both shutdown plans unavailable"),
            }
        }
        let [Some(p), Some(h)] = *positions else {
            bail!("missing shutdown positions")
        };
        let mut failed = false;
        for (leg, pos) in [(LegRole::Primary, p), (LegRole::Hedge, h)] {
            let qty = pos.abs();
            if qty.is_zero() {
                continue;
            }
            if pass.budget.write_fenced(self.leg_spec(leg).venue) {
                failed = true;
                continue;
            }
            if pos.abs() < self.leg_spec(leg).step_size {
                bail!("nonzero residual below reduction step");
            }
            // Naked and same-side positions also bypass pair admission.
            pass.budget
                .admit_locked_excess(self.leg_spec(leg).venue, true)?;
            let book = match leg {
                LegRole::Primary => fetch_shutdown_book(&self.primary, pass.now()).await,
                LegRole::Hedge => fetch_shutdown_book(&self.hedge, pass.now()).await,
            };
            let Ok(Some(plan)) = self.plan_shutdown_leg(leg, pos, qty, book, slip, pass) else {
                failed = true;
                continue;
            };
            let (full, _) = self.send_reduction(leg, plan, positions, pass).await?;
            failed |= !full;
        }
        ensure!(!failed, "shutdown preparation or reduction incomplete");
        Ok(())
    }
}
