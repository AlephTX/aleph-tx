//! Hedge-preserving graceful shutdown flatten for [`PairBasisCoordinator`].
//!
//! Guarantees that a single-venue outage, book fetch failure, or pre-send rejection during
//! shutdown NEVER closes the healthy leg of an active opposite-sign hedge and manufactures naked
//! directional exposure on the unreachable venue.

use super::{
    PairBasisCoordinator, ShutdownBudget,
    budget::Reads,
    proof::{StopOrder, StopPass},
};
use crate::runtime::venue_port::{LegRole, VenueAccountState, VenuePort};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use std::time::Instant;

use crate::strategy::pair_basis::protective_unwind_price;

use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;

pub(crate) const MIN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

#[derive(Clone, Copy)]
struct LegPlan {
    buy: bool,
    qty: Decimal,
    px: Decimal,
    valid_until_ms: u64,
}

async fn fetch_shutdown_book<V: VenuePort>(
    port: &V,
    base_now_ms: u64,
) -> Result<NormalizedLegBook> {
    let started = ShutdownBudget::mono_now();
    crate::runtime::venue_port::live::fetch_book_paced_with_clock(port, || {
        let elapsed_ms = u64::try_from(
            ShutdownBudget::mono_now()
                .saturating_duration_since(started)
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        base_now_ms.saturating_add(elapsed_ms)
    })
    .await
}

/// Maximum `reduce_only` quantity to flatten on `healthy_pos` without breaking an active
/// opposite-sign hedge against `other_pos` (which remains open on the opposing leg).
pub(crate) fn safe_single_leg_flatten_qty(healthy_pos: Decimal, other_pos: Decimal) -> Decimal {
    if healthy_pos.is_zero() {
        return Decimal::ZERO;
    }
    if !other_pos.is_zero() && healthy_pos.is_sign_positive() != other_pos.is_sign_positive() {
        (healthy_pos.abs() - other_pos.abs()).max(Decimal::ZERO)
    } else {
        healthy_pos.abs()
    }
}

enum PreparedLeg {
    Ready(Decimal),
    Unavailable,
    Unsafe,
}
impl PreparedLeg {
    fn checked(st: &VenueAccountState) -> Self {
        if st.is_authoritative && st.open_orders_count == 0 {
            Self::Ready(st.position_qty)
        } else {
            Self::Unsafe
        }
    }
    fn position(&self) -> Option<Decimal> {
        if let Self::Ready(qty) = self {
            Some(*qty)
        } else {
            None
        }
    }
}

enum InitialLegPrep {
    Done(PreparedLeg),
    NeedsCancel { unavailable: PreparedLeg },
}

async fn prep_leg_initial<V: VenuePort>(
    port: &V,
    local_open: bool,
    now_ms: u64,
    init_fence: Instant,
) -> InitialLegPrep {
    if local_open {
        return InitialLegPrep::NeedsCancel {
            unavailable: PreparedLeg::Unavailable,
        };
    }
    let Ok(st) = port.fetch_account_since(now_ms, init_fence).await else {
        return InitialLegPrep::Done(PreparedLeg::Unavailable);
    };
    if !st.is_authoritative {
        return InitialLegPrep::Done(PreparedLeg::Unsafe);
    }
    if st.position_qty.is_zero() && st.open_orders_count == 0 {
        return InitialLegPrep::Done(PreparedLeg::Ready(Decimal::ZERO));
    }
    // Once an unexpected live position or resting order was observed, never
    // replace it with a locally flat position after a failed refresh.
    InitialLegPrep::NeedsCancel {
        unavailable: PreparedLeg::Unsafe,
    }
}

async fn prep_both_legs_for_shutdown<P: VenuePort, H: VenuePort>(
    primary: &P,
    hedge: &H,
    p_local_open: bool,
    h_local_open: bool,
    now_ms: u64,
    prev_fence: Option<Instant>,
) -> (PreparedLeg, PreparedLeg, Instant) {
    let init_fence = super::fresh_monotonic_fence(prev_fence);
    let (p_init, h_init) = tokio::join!(
        prep_leg_initial(primary, p_local_open, now_ms, init_fence),
        prep_leg_initial(hedge, h_local_open, now_ms, init_fence),
    );
    let (p_cancel, h_cancel) = tokio::join!(
        async {
            match p_init {
                InitialLegPrep::Done(leg) => Ok(leg),
                InitialLegPrep::NeedsCancel { unavailable } => {
                    if primary.cancel_all().await.is_ok() {
                        Err(unavailable)
                    } else {
                        Ok(unavailable)
                    }
                }
            }
        },
        async {
            match h_init {
                InitialLegPrep::Done(leg) => Ok(leg),
                InitialLegPrep::NeedsCancel { unavailable } => {
                    if hedge.cancel_all().await.is_ok() {
                        Err(unavailable)
                    } else {
                        Ok(unavailable)
                    }
                }
            }
        },
    );
    if p_cancel.is_ok() && h_cancel.is_ok() {
        return (
            p_cancel.ok().unwrap_or(PreparedLeg::Unavailable),
            h_cancel.ok().unwrap_or(PreparedLeg::Unavailable),
            init_fence,
        );
    }
    let post_fence = super::fresh_monotonic_fence(Some(init_fence));
    let (p_final, h_final) = tokio::join!(
        async {
            match p_cancel {
                Ok(leg) => leg,
                Err(unavailable) => match primary.fetch_account_since(now_ms, post_fence).await {
                    Ok(st) => PreparedLeg::checked(&st),
                    Err(_) => unavailable,
                },
            }
        },
        async {
            match h_cancel {
                Ok(leg) => leg,
                Err(unavailable) => match hedge.fetch_account_since(now_ms, post_fence).await {
                    Ok(st) => PreparedLeg::checked(&st),
                    Err(_) => unavailable,
                },
            }
        },
    );
    (p_final, h_final, post_fence)
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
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
        if self.cfg.dry_run || self.halted {
            return Ok(());
        }
        let p_local_open = !self.core.inv_primary().is_zero();
        let h_local_open = !self.core.inv_hedge().is_zero();
        let start = ShutdownBudget::mono_now();
        let prev_fence = budget.last_fence;
        let prep = prep_both_legs_for_shutdown(
            &self.primary,
            &self.hedge,
            p_local_open,
            h_local_open,
            now_ms,
            prev_fence,
        );
        if start >= budget.write_until {
            self.shutdown_state.unverified = true;
            self.halted = true;
            bail!("single pair shutdown prepare deadline");
        }
        let Ok((p_prep, h_prep, prep_fence)) =
            tokio::time::timeout_at(budget.write_until.into(), prep).await
        else {
            self.shutdown_state.unverified = true;
            self.halted = true;
            bail!("single pair shutdown prepare timeout");
        };
        budget.last_fence = Some(budget.last_fence.map_or(prep_fence, |f| f.max(prep_fence)));
        let now_ms = now_ms.saturating_add(
            ShutdownBudget::mono_now()
                .saturating_duration_since(start)
                .as_millis() as u64,
        );
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep, budget)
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
        if self.cfg.dry_run || self.halted {
            return (false, Ok(()));
        }
        let prep = |cancel: &Result<usize>, acct: &Result<VenueAccountState>| match acct {
            Ok(st) if cancel.is_ok() => PreparedLeg::checked(st),
            Ok(_) => PreparedLeg::Unsafe,
            Err(_) => PreparedLeg::Unavailable,
        };
        let p_prep = prep(&cancels.0, &accts.0);
        let h_prep = prep(&cancels.1, &accts.1);
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep, budget)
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
        let qty = quantize_step_qty(target_qty, step)?;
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
            valid_until_ms,
        }))
    }

    async fn flatten_with_prepared_positions(
        &mut self,
        now_ms: u64,
        p_prep: PreparedLeg,
        h_prep: PreparedLeg,
        budget: &mut ShutdownBudget,
    ) -> (bool, Result<()>) {
        if matches!(p_prep, PreparedLeg::Unsafe) || matches!(h_prep, PreparedLeg::Unsafe) {
            self.halted = true;
            return (
                false,
                Err(anyhow::anyhow!(
                    "shutdown cancel or account precondition failed"
                )),
            );
        }
        let mut positions = [p_prep.position(), h_prep.position()];
        let mut pass = StopPass {
            allowance: budget.begin_slot(),
            budget,
            now_ms,
            start: ShutdownBudget::mono_now(),
            sent: false,
            paired: false,
            standby: std::time::Duration::ZERO,
        };
        let deadline = pass.budget.write_until;
        let result = if ShutdownBudget::mono_now() >= deadline {
            Err(anyhow::anyhow!("shutdown dispatch deadline"))
        } else {
            tokio::time::timeout_at(
                deadline.into(),
                self.reduce_prepared(&mut positions, &mut pass),
            )
            .await
            .unwrap_or_else(|_| {
                // The in-flight future may already have crossed before_send. Never reuse its pre-write snapshot.
                pass.sent = true;
                self.shutdown_state.unverified = true;
                Err(anyhow::anyhow!("shutdown dispatch deadline"))
            })
        };
        if pass.sent && self.shutdown_state.unverified {
            pass.budget.leave_unresolved(pass.allowance + pass.standby);
        }
        self.core.reconcile_positions(
            positions[0].unwrap_or_else(|| self.core.inv_primary()),
            positions[1].unwrap_or_else(|| self.core.inv_hedge()),
            0,
            0,
            pass.now(),
        );
        if result.is_err() {
            self.halted = true;
        }
        (pass.sent, result)
    }

    fn checked_stop_plan(&self, leg: LegRole, pos: Decimal, plan: LegPlan) -> Result<StopOrder> {
        let LegPlan {
            buy,
            qty,
            px,
            valid_until_ms,
        } = plan;
        let px = self
            .quantize_leg_limit_price(leg, px, buy)
            .context("invalid shutdown tick")?;
        let req = self.build_slice_plan_request(leg, qty, pos, buy, true, px, Decimal::ONE);
        let depeg = if self.audit.requires_cross_stablecoin_peg {
            Decimal::try_from(self.cfg.cross_stablecoin_max_depeg_bps)?
                .checked_div(Decimal::from(10_000))
                .context("invalid shutdown FX band")?
        } else {
            Decimal::ZERO
        };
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
        let idx = usize::from(leg == LegRole::Hedge);
        let order = self.checked_stop_plan(
            leg,
            positions[idx].context("missing shutdown position")?,
            plan,
        )?;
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
            let qty = quantize_step_qty(excess, self.leg_spec(leg).step_size)?;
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
            let now = pass.now_ms;
            let (pb, hb) = tokio::join!(
                fetch_shutdown_book(&self.primary, now),
                fetch_shutdown_book(&self.hedge, now)
            );
            let pp = self.plan_shutdown_leg(LegRole::Primary, p, p.abs(), pb, slip, pass);
            let hp = self.plan_shutdown_leg(LegRole::Hedge, h, h.abs(), hb, slip, pass);
            let primary_ready = matches!(pp, Ok(Some(_)));
            match (pp, hp) {
                (Ok(Some(mut primary)), Ok(Some(mut hedge))) => {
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
                    // Reject a known impossible hedge before taking down the primary.
                    self.checked_stop_plan(LegRole::Hedge, h, hedge)?;
                    primary.valid_until_ms = primary.valid_until_ms.min(hedge.valid_until_ms);
                    pass.reserve_pair();
                    let (full, recovered) = self
                        .send_reduction(LegRole::Primary, primary, positions, pass)
                        .await?;
                    let rem = positions[0].context("missing primary position")?;
                    // Keep the legacy full-fill dust rule only for synchronous, certain fills.
                    // A recovered fill always uses the exact verified remaining quantity.
                    let against = if !recovered && full && rem.abs() < self.cfg.primary.step_size {
                        Decimal::ZERO
                    } else {
                        rem
                    };
                    let target = safe_single_leg_flatten_qty(h, against).min(hedge.qty);
                    if !target.is_zero() {
                        pass.start_hedge();
                        if recovered || pass.now() > hedge.valid_until_ms {
                            let now = pass.now();
                            let book = pass
                                .budget
                                .probe(
                                    &mut pass.allowance,
                                    Reads::reprice(self.cfg.hedge.venue)?,
                                    fetch_shutdown_book(&self.hedge, now),
                                )
                                .await?;
                            hedge = self
                                .plan_shutdown_leg(LegRole::Hedge, h, target, Ok(book), slip, pass)?
                                .context("missing refreshed shutdown hedge plan")?;
                        } else {
                            hedge.qty = quantize_step_qty(target, self.cfg.hedge.step_size)?;
                            ensure!(
                                hedge.qty > Decimal::ZERO,
                                "hedge excess below reduction step"
                            );
                        }
                        let (h_full, _) = self
                            .send_reduction(LegRole::Hedge, hedge, positions, pass)
                            .await?;
                        ensure!(h_full, "hedge shutdown flatten incomplete");
                    }
                    ensure!(full, "primary shutdown flatten incomplete");
                    if recovered {
                        ensure!(
                            positions.iter().all(|x| x == &Some(Decimal::ZERO)),
                            "verified shutdown residual"
                        );
                    }
                    return Ok(());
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
        let mut failed = positions.iter().any(Option::is_none);
        for (i, leg) in [LegRole::Primary, LegRole::Hedge].into_iter().enumerate() {
            let Some(pos) = positions[i] else { continue };
            let qty = if positions[1 - i].is_some() {
                pos.abs()
            } else {
                // An unexpected position on the readable side means the local
                // inventory is not usable evidence for the unavailable side.
                let (local, opposite) = if i == 0 {
                    (self.core.inv_primary(), self.core.inv_hedge())
                } else {
                    (self.core.inv_hedge(), self.core.inv_primary())
                };
                ensure!(
                    pos == local,
                    "shutdown positions changed during venue outage"
                );
                safe_single_leg_flatten_qty(pos, opposite)
            };
            if qty.is_zero() {
                continue;
            }
            let book = match leg {
                LegRole::Primary => fetch_shutdown_book(&self.primary, pass.now()).await,
                LegRole::Hedge => fetch_shutdown_book(&self.hedge, pass.now()).await,
            };
            if pos.abs() < self.leg_spec(leg).step_size {
                bail!("nonzero residual below reduction step");
            }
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
