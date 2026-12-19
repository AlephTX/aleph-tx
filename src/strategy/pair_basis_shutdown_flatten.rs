//! Hedge-preserving graceful shutdown flatten for [`PairBasisCoordinator`].
//!
//! Guarantees that a single-venue outage, book fetch failure, or pre-send rejection during
//! shutdown NEVER closes the healthy leg of an active opposite-sign hedge and manufactures naked
//! directional exposure on the unreachable venue.

use super::PairBasisCoordinator;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueAccountState, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::protective_unwind_price;
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;

const MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

async fn fetch_shutdown_book<V: VenuePort>(
    port: &V,
    base_now_ms: u64,
) -> Result<NormalizedLegBook> {
    let started = std::time::Instant::now();
    crate::runtime::venue_port::live::fetch_book_paced_with_clock(port, || {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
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

enum ShutdownLegDispatch {
    FilledOrTerminal {
        filled_qty: Decimal,
        status: VenueOrderStatus,
    },
    Uncertain,
    Failed {
        definitely_unsent: bool,
    },
}

async fn prep_leg_for_shutdown<V: VenuePort>(
    port: &V,
    leg: LegRole,
    local_open: bool,
    now_ms: u64,
) -> Result<Decimal> {
    if local_open {
        port.cancel_all()
            .await
            .map_err(|e| anyhow::anyhow!("{} shutdown cancel_all failed: {e}", leg.as_str()))?;
        let acct = port
            .fetch_account(now_ms)
            .await
            .map_err(|e| anyhow::anyhow!("{} shutdown fetch_account failed: {e}", leg.as_str()))?;
        ensure!(
            acct.is_authoritative,
            "non-authoritative {} account during shutdown flatten",
            leg.as_str()
        );
        return Ok(acct.position_qty);
    }
    let a0 = port
        .fetch_account(now_ms)
        .await
        .map_err(|e| anyhow::anyhow!("{} shutdown fetch_account failed: {e}", leg.as_str()))?;
    ensure!(
        a0.is_authoritative,
        "non-authoritative {} account during shutdown flatten",
        leg.as_str()
    );
    if a0.position_qty.is_zero() && a0.open_orders_count == 0 {
        return Ok(Decimal::ZERO);
    }
    port.cancel_all()
        .await
        .map_err(|e| anyhow::anyhow!("{} shutdown cancel_all failed: {e}", leg.as_str()))?;
    let a1 = port
        .fetch_account(now_ms)
        .await
        .map_err(|e| anyhow::anyhow!("{} shutdown fetch_account failed: {e}", leg.as_str()))?;
    ensure!(
        a1.is_authoritative,
        "non-authoritative {} account during shutdown flatten",
        leg.as_str()
    );
    Ok(a1.position_qty)
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Gracefully flatten open non-halted live legs using ONE journaled `reduce_only` IOC order
    /// per leg before [`Self::verify_clean_shutdown`].
    ///
    /// Never fires orders in `dry_run`, never auto-flattens an already-halted uncertain slot
    /// (operator must run explicit `--portfolio-flatten-once`), never skips authoritative venue
    /// queries merely because local inventory reads zero, preserves intact opposite-sign hedges
    /// when the opposing venue is unreachable before dispatch, and tracks the Hedge leg if a
    /// dispatched Primary flatten hits `UncertainTimeout`.
    pub async fn flatten_for_shutdown(&mut self, now_ms: u64) -> Result<()> {
        if self.cfg.dry_run || self.halted {
            return Ok(());
        }
        let p_local_open = !self.core.inv_primary().is_zero();
        let h_local_open = !self.core.inv_hedge().is_zero();
        let (p_prep, h_prep) = tokio::join!(
            prep_leg_for_shutdown(&self.primary, LegRole::Primary, p_local_open, now_ms),
            prep_leg_for_shutdown(&self.hedge, LegRole::Hedge, h_local_open, now_ms),
        );
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep)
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
        if self.cfg.dry_run || self.halted {
            return (false, Ok(()));
        }
        let prep = |leg: LegRole,
                    cancel: &Result<usize>,
                    acct: &Result<VenueAccountState>|
         -> Result<Decimal> {
            if let Err(err) = cancel {
                bail!("{} shutdown cancel_all failed: {err}", leg.as_str());
            }
            let st = acct.as_ref().map_err(|err| {
                anyhow::anyhow!("{} shutdown fetch_account failed: {err}", leg.as_str())
            })?;
            ensure!(
                st.is_authoritative,
                "non-authoritative {} account during shutdown flatten",
                leg.as_str()
            );
            Ok(st.position_qty)
        };
        let p_prep = prep(LegRole::Primary, &cancels.0, &accts.0);
        let h_prep = prep(LegRole::Hedge, &cancels.1, &accts.1);
        self.flatten_with_prepared_positions(now_ms, p_prep, h_prep)
            .await
    }

    fn plan_shutdown_leg(
        &self,
        leg: LegRole,
        pos: Decimal,
        target_qty: Decimal,
        book_res: Result<NormalizedLegBook>,
        slip: f64,
    ) -> Result<Option<(bool, Decimal, Decimal)>> {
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
        let book = book_res?;
        let is_buy = pos < Decimal::ZERO;
        let limit_px = protective_unwind_price(&book, is_buy, slip)?;
        Ok(Some((is_buy, qty, limit_px)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_shutdown_leg(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_px: Decimal,
        now_ms: u64,
        inv: &mut Option<Decimal>,
        dispatched_any: &mut bool,
        first_err: &mut Option<anyhow::Error>,
    ) -> ShutdownLegDispatch {
        let unresolved_before = self
            .journal
            .as_ref()
            .map_or(0, ExecutionJournal::unresolved_count);
        *dispatched_any = true;
        let res = match self
            .dispatch_leg(
                leg,
                OrderPurpose::Shutdown,
                is_buy,
                qty,
                limit_px,
                OrderTimeInForce::Ioc,
                true,
                now_ms,
                None,
            )
            .await
        {
            Ok(r) => r,
            Err(err) => {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                first_err.get_or_insert(err);
                let unresolved_after = self
                    .journal
                    .as_ref()
                    .map_or(0, ExecutionJournal::unresolved_count);
                let definitely_unsent =
                    self.journal.is_some() && unresolved_after == unresolved_before;
                return ShutdownLegDispatch::Failed { definitely_unsent };
            }
        };
        if res.status == VenueOrderStatus::UncertainTimeout {
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return ShutdownLegDispatch::Uncertain;
        }
        let delta = if is_buy {
            res.filled_qty
        } else {
            -res.filled_qty
        };
        if let Some(v) = inv.as_mut() {
            *v += delta;
        }
        ShutdownLegDispatch::FilledOrTerminal {
            filled_qty: res.filled_qty,
            status: res.status,
        }
    }

    async fn flatten_with_prepared_positions(
        &mut self,
        now_ms: u64,
        p_prep: Result<Decimal>,
        h_prep: Result<Decimal>,
    ) -> (bool, Result<()>) {
        let local_p = self.core.inv_primary();
        let local_h = self.core.inv_hedge();
        let mut dispatched_any = false;
        let mut first_err: Option<anyhow::Error> = None;
        let mut p_inv = match p_prep {
            Ok(pos) => Some(pos),
            Err(err) => {
                self.halted = true;
                first_err = Some(err);
                None
            }
        };
        let mut h_inv = match h_prep {
            Ok(pos) => Some(pos),
            Err(err) => {
                self.halted = true;
                first_err.get_or_insert(err);
                None
            }
        };
        let slip = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS);

        match (p_inv, h_inv) {
            (Some(p_pos), Some(h_pos))
                if !p_pos.is_zero()
                    && !h_pos.is_zero()
                    && p_pos.is_sign_positive() != h_pos.is_sign_positive() =>
            {
                let (p_book, h_book) = tokio::join!(
                    fetch_shutdown_book(&self.primary, now_ms),
                    fetch_shutdown_book(&self.hedge, now_ms),
                );
                let p_plan =
                    self.plan_shutdown_leg(LegRole::Primary, p_pos, p_pos.abs(), p_book, slip);
                let h_plan =
                    self.plan_shutdown_leg(LegRole::Hedge, h_pos, h_pos.abs(), h_book, slip);
                match (p_plan, h_plan) {
                    (Ok(Some((p_buy, p_qty, p_px))), Ok(Some((h_buy, h_qty, h_px)))) => {
                        let outcome = self
                            .dispatch_shutdown_leg(
                                LegRole::Primary,
                                p_buy,
                                p_qty,
                                p_px,
                                now_ms,
                                &mut p_inv,
                                &mut dispatched_any,
                                &mut first_err,
                            )
                            .await;
                        let h_target = match outcome {
                            ShutdownLegDispatch::Uncertain
                            | ShutdownLegDispatch::Failed {
                                definitely_unsent: false,
                            } => h_qty,
                            ShutdownLegDispatch::Failed {
                                definitely_unsent: true,
                            } => safe_single_leg_flatten_qty(h_pos, p_pos).min(h_qty),
                            ShutdownLegDispatch::FilledOrTerminal { filled_qty, status } => {
                                let p_rem = p_inv.unwrap_or(p_pos);
                                let effective_p_rem = if filled_qty >= p_qty
                                    && p_rem.abs() < self.cfg.primary.step_size
                                {
                                    Decimal::ZERO
                                } else {
                                    p_rem
                                };
                                if filled_qty < p_qty {
                                    self.halted = true;
                                    first_err.get_or_insert_with(|| {
                                        anyhow::anyhow!(
                                            "primary shutdown flatten incomplete ({status:?}, {p_rem} remaining)"
                                        )
                                    });
                                }
                                safe_single_leg_flatten_qty(h_pos, effective_p_rem).min(h_qty)
                            }
                        };
                        if h_target.is_zero() {
                            tracing::warn!(
                                pair_id = %self.cfg.pair_id,
                                %h_pos,
                                p_rem = %p_inv.unwrap_or(p_pos),
                                "preserving hedge leg during shutdown because primary leg remained open"
                            );
                        } else {
                            match quantize_step_qty(h_target, self.cfg.hedge.step_size) {
                                Ok(adj_qty) if adj_qty > Decimal::ZERO => {
                                    if let ShutdownLegDispatch::FilledOrTerminal {
                                        filled_qty,
                                        status,
                                    } = self
                                        .dispatch_shutdown_leg(
                                            LegRole::Hedge,
                                            h_buy,
                                            adj_qty,
                                            h_px,
                                            now_ms,
                                            &mut h_inv,
                                            &mut dispatched_any,
                                            &mut first_err,
                                        )
                                        .await
                                        && filled_qty < adj_qty
                                    {
                                        self.halted = true;
                                        first_err.get_or_insert_with(|| {
                                            anyhow::anyhow!(
                                                "hedge shutdown flatten incomplete ({status:?})"
                                            )
                                        });
                                    }
                                }
                                Ok(_) => {
                                    self.halted = true;
                                    first_err.get_or_insert_with(|| {
                                        anyhow::anyhow!(
                                            "hedge unhedged excess below reduction step"
                                        )
                                    });
                                }
                                Err(err) => {
                                    self.halted = true;
                                    first_err.get_or_insert(err);
                                }
                            }
                        }
                    }
                    (Ok(Some((p_buy, _, p_px))), Err(h_err)) => {
                        self.halted = true;
                        first_err.get_or_insert(h_err);
                        let excess = safe_single_leg_flatten_qty(p_pos, h_pos);
                        if excess.is_zero() {
                            tracing::warn!(
                                pair_id = %self.cfg.pair_id,
                                %p_pos,
                                %h_pos,
                                "preserving primary leg hedge during shutdown because hedge leg planning failed"
                            );
                        } else if let Ok(q) = quantize_step_qty(excess, self.cfg.primary.step_size)
                            && q > Decimal::ZERO
                        {
                            let _ = self
                                .dispatch_shutdown_leg(
                                    LegRole::Primary,
                                    p_buy,
                                    q,
                                    p_px,
                                    now_ms,
                                    &mut p_inv,
                                    &mut dispatched_any,
                                    &mut first_err,
                                )
                                .await;
                        }
                    }
                    (Err(p_err), Ok(Some((h_buy, _, h_px)))) => {
                        self.halted = true;
                        first_err.get_or_insert(p_err);
                        let excess = safe_single_leg_flatten_qty(h_pos, p_pos);
                        if excess.is_zero() {
                            tracing::warn!(
                                pair_id = %self.cfg.pair_id,
                                %h_pos,
                                %p_pos,
                                "preserving hedge leg during shutdown because primary leg planning failed"
                            );
                        } else if let Ok(q) = quantize_step_qty(excess, self.cfg.hedge.step_size)
                            && q > Decimal::ZERO
                        {
                            let _ = self
                                .dispatch_shutdown_leg(
                                    LegRole::Hedge,
                                    h_buy,
                                    q,
                                    h_px,
                                    now_ms,
                                    &mut h_inv,
                                    &mut dispatched_any,
                                    &mut first_err,
                                )
                                .await;
                        }
                    }
                    (p_res, h_res) => {
                        self.halted = true;
                        if let Err(err) = p_res {
                            first_err.get_or_insert(err);
                        }
                        if let Err(err) = h_res {
                            first_err.get_or_insert(err);
                        }
                    }
                }
            }
            (Some(pos), None) | (None, Some(pos)) => {
                let (leg, other_known) = if p_inv.is_some() {
                    (LegRole::Primary, local_h)
                } else {
                    (LegRole::Hedge, local_p)
                };
                let target_qty = safe_single_leg_flatten_qty(pos, other_known);
                if target_qty.is_zero() {
                    if !pos.is_zero() {
                        tracing::warn!(
                            pair_id = %self.cfg.pair_id,
                            healthy_leg = leg.as_str(),
                            healthy_pos = %pos,
                            unreachable_known_pos = %other_known,
                            "preserving healthy leg hedge because opposing leg is unreachable during shutdown"
                        );
                    }
                } else {
                    let book_res = match leg {
                        LegRole::Primary => fetch_shutdown_book(&self.primary, now_ms).await,
                        LegRole::Hedge => fetch_shutdown_book(&self.hedge, now_ms).await,
                    };
                    match self.plan_shutdown_leg(leg, pos, target_qty, book_res, slip) {
                        Ok(Some((is_buy, qty, limit_px))) => {
                            let inv = match leg {
                                LegRole::Primary => &mut p_inv,
                                LegRole::Hedge => &mut h_inv,
                            };
                            if let ShutdownLegDispatch::FilledOrTerminal { filled_qty, status } =
                                self.dispatch_shutdown_leg(
                                    leg,
                                    is_buy,
                                    qty,
                                    limit_px,
                                    now_ms,
                                    inv,
                                    &mut dispatched_any,
                                    &mut first_err,
                                )
                                .await
                                && filled_qty < qty
                            {
                                self.halted = true;
                                first_err.get_or_insert_with(|| {
                                    anyhow::anyhow!(
                                        "{} shutdown flatten incomplete ({status:?})",
                                        leg.as_str()
                                    )
                                });
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.halted = true;
                            first_err.get_or_insert(err);
                        }
                    }
                }
            }
            (Some(p_pos), Some(h_pos)) => {
                for (leg, pos) in [(LegRole::Primary, p_pos), (LegRole::Hedge, h_pos)] {
                    if pos.is_zero() {
                        continue;
                    }
                    let book_res = match leg {
                        LegRole::Primary => fetch_shutdown_book(&self.primary, now_ms).await,
                        LegRole::Hedge => fetch_shutdown_book(&self.hedge, now_ms).await,
                    };
                    match self.plan_shutdown_leg(leg, pos, pos.abs(), book_res, slip) {
                        Ok(Some((is_buy, qty, limit_px))) => {
                            let inv = match leg {
                                LegRole::Primary => &mut p_inv,
                                LegRole::Hedge => &mut h_inv,
                            };
                            if let ShutdownLegDispatch::FilledOrTerminal { filled_qty, status } =
                                self.dispatch_shutdown_leg(
                                    leg,
                                    is_buy,
                                    qty,
                                    limit_px,
                                    now_ms,
                                    inv,
                                    &mut dispatched_any,
                                    &mut first_err,
                                )
                                .await
                                && filled_qty < qty
                            {
                                self.halted = true;
                                first_err.get_or_insert_with(|| {
                                    anyhow::anyhow!(
                                        "{} shutdown flatten incomplete ({status:?})",
                                        leg.as_str()
                                    )
                                });
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.halted = true;
                            first_err.get_or_insert(err);
                        }
                    }
                }
            }
            (None, None) => {}
        }

        let final_p = p_inv.unwrap_or(local_p);
        let final_h = h_inv.unwrap_or(local_h);
        self.core
            .reconcile_positions(final_p, final_h, 0, 0, now_ms);
        if let Some(err) = first_err {
            return (dispatched_any, Err(err));
        }
        (dispatched_any, Ok(()))
    }
}
