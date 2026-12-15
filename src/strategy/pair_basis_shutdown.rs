//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

use super::PairBasisCoordinator;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::protective_unwind_price;
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;

const MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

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
    pub(in super::super) fn journal_terminal(
        &mut self,
        result: &VenueOrderResult,
        now_ms: u64,
    ) -> Result<()> {
        let Some(journal) = &mut self.journal else {
            return Ok(());
        };
        if let Some(record) = super::super::dispatch::result_record(result, now_ms) {
            journal.append(&record)?;
        }
        Ok(())
    }

    /// Read the freshest available live book for `leg` right before pricing an orphan unwind so
    /// post-ALO or post-Leg-2 unwinds never price behind a moved market using pre-Leg-1 snapshots.
    pub(super) async fn fetch_fresh_leg_book_for_unwind(
        &self,
        leg: LegRole,
        now_ms: u64,
    ) -> Option<NormalizedLegBook> {
        let fast = match leg {
            LegRole::Primary => self.primary.try_read_fast_book(now_ms),
            LegRole::Hedge => self.hedge.try_read_fast_book(now_ms),
        };
        if fast.is_some() {
            return fast;
        }
        match leg {
            LegRole::Primary => self.primary.fetch_book(now_ms).await.ok(),
            LegRole::Hedge => self.hedge.fetch_book(now_ms).await.ok(),
        }
    }

    /// Gracefully flatten open non-halted live legs using ONE journaled `reduce_only` IOC order
    /// per leg before [`Self::verify_clean_shutdown`].
    ///
    /// Never fires orders in `dry_run`, never auto-flattens an already-halted uncertain slot
    /// (operator must run explicit `--portfolio-flatten-once`), never skips authoritative venue
    /// queries merely because local inventory reads zero, and never abandons the Hedge leg if the
    /// Primary flatten hits `UncertainTimeout` or a submit error.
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
                if first_err.is_none() {
                    first_err = Some(err);
                }
                None
            }
        };
        let slip = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS);
        for (leg, pos_opt, step) in [
            (LegRole::Primary, p_inv, self.cfg.primary.step_size),
            (LegRole::Hedge, h_inv, self.cfg.hedge.step_size),
        ] {
            let Some(pos) = pos_opt else {
                continue;
            };
            if pos.is_zero() {
                continue;
            }
            if pos.abs() < step {
                first_err.get_or_insert_with(|| {
                    anyhow::anyhow!("{} nonzero residual below reduction step", leg.as_str())
                });
                continue;
            }
            let book = match leg {
                LegRole::Primary => self.primary.fetch_book(now_ms).await,
                LegRole::Hedge => self.hedge.fetch_book(now_ms).await,
            };
            let book = match book {
                Ok(b) => b,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
            let is_buy = pos < Decimal::ZERO;
            let qty = match quantize_step_qty(pos.abs(), step) {
                Ok(q) => q,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
            if qty <= Decimal::ZERO {
                continue;
            }
            let limit_px = match protective_unwind_price(&book, is_buy, slip) {
                Ok(px) => px,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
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
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            };
            if res.status == VenueOrderStatus::UncertainTimeout {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                continue;
            }
            let delta = if is_buy {
                res.filled_qty
            } else {
                -res.filled_qty
            };
            match leg {
                LegRole::Primary => {
                    if let Some(ref mut v) = p_inv {
                        *v += delta;
                    }
                }
                LegRole::Hedge => {
                    if let Some(ref mut v) = h_inv {
                        *v += delta;
                    }
                }
            }
        }
        let final_p = p_inv.unwrap_or_else(|| self.core.inv_primary());
        let final_h = h_inv.unwrap_or_else(|| self.core.inv_hedge());
        self.core
            .reconcile_positions(final_p, final_h, 0, 0, now_ms);
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Strict fail-closed shutdown verification across ANY two venues.
    ///
    /// Never reuses cached zero state: requires FRESH authoritative account queries from BOTH
    /// venues proving zero open orders, zero position, and zero unresolved journal intents.
    pub async fn verify_clean_shutdown(&mut self, now_ms: u64) -> Result<()> {
        // In dry-run mode zero live orders are ever placed, so skip write-side cancel_all
        // (allowing read-only credentials) while STILL enforcing fresh authoritative account checks.
        let (c1, c2) = if self.cfg.dry_run {
            (Ok(0), Ok(0))
        } else {
            tokio::join!(self.primary.cancel_all(), self.hedge.cancel_all())
        };
        let (a1, a2) = tokio::join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        );

        let mut failures: Vec<String> = Vec::new();
        if let Err(err) = c1 {
            failures.push(format!("primary_cancel_failed:{err}"));
        }
        if let Err(err) = c2 {
            failures.push(format!("hedge_cancel_failed:{err}"));
        }
        for (label, acct_res) in [("primary", a1), ("hedge", a2)] {
            match acct_res {
                Err(err) => failures.push(format!("{label}_account_query_failed:{err}")),
                Ok(st) => {
                    if !st.is_authoritative {
                        failures.push(format!("{label}_account_non_authoritative"));
                    }
                    if st.open_orders_count > 0 {
                        failures.push(format!("{label}_open_orders:{}", st.open_orders_count));
                    }
                    if !st.position_qty.is_zero() {
                        failures.push(format!("{label}_residual_position:{}", st.position_qty));
                    }
                }
            }
        }
        let unresolved = self
            .journal
            .as_ref()
            .map(ExecutionJournal::unresolved_count)
            .unwrap_or(0);
        if unresolved > 0 {
            failures.push(format!("unresolved_journal_intents:{unresolved}"));
        }

        let journal_ns = JournalNs(now_ms.saturating_mul(1_000_000));
        if !failures.is_empty() {
            let reason = failures.join("; ");
            if let Some(journal) = &mut self.journal {
                let epoch = journal.session_epoch();
                let _ = journal.append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch: epoch,
                    reason: reason.clone(),
                    unresolved_count: unresolved,
                    journal_ns,
                    positions: None,
                });
            }
            bail!("shutdown_unverified: {reason}");
        }

        if let Some(journal) = &mut self.journal {
            let epoch = journal.session_epoch();
            journal.append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch: epoch,
                journal_ns,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pair_basis_shutdown_tests.rs"]
mod tests;
