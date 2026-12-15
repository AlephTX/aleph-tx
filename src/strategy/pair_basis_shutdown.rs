//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

use super::PairBasisCoordinator;
use crate::runtime::venue_port::{LegRole, OrderTimeInForce, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::quantize_step_qty;
use crate::strategy::pair_basis::protective_unwind_price;
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;

const MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Gracefully flatten open non-halted live legs using ONE journaled `reduce_only` IOC order
    /// per leg before [`Self::verify_clean_shutdown`].
    ///
    /// Never fires orders in `dry_run`, never auto-flattens an already-halted uncertain slot
    /// (operator must run explicit `--portfolio-flatten-once`), and never double-submits on
    /// `UncertainTimeout`.
    pub async fn flatten_for_shutdown(&mut self, now_ms: u64) -> Result<()> {
        if self.cfg.dry_run
            || self.halted
            || (self.core.inv_primary().abs() <= self.dust_qty
                && self.core.inv_hedge().abs() <= self.dust_qty)
        {
            return Ok(());
        }
        let (c1, c2) = tokio::join!(self.primary.cancel_all(), self.hedge.cancel_all());
        c1?;
        c2?;
        let (p_acct, h_acct) = tokio::try_join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        )?;
        ensure!(
            p_acct.is_authoritative && h_acct.is_authoritative,
            "non-authoritative venue account during shutdown flatten"
        );
        let slip = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS);
        let mut p_inv = p_acct.position_qty;
        let mut h_inv = h_acct.position_qty;
        for (leg, pos, step) in [
            (LegRole::Primary, p_inv, self.cfg.primary.step_size),
            (LegRole::Hedge, h_inv, self.cfg.hedge.step_size),
        ] {
            if pos.abs() <= self.dust_qty {
                continue;
            }
            let book = match leg {
                LegRole::Primary => self.primary.fetch_book(now_ms).await?,
                LegRole::Hedge => self.hedge.fetch_book(now_ms).await?,
            };
            let is_buy = pos < Decimal::ZERO;
            let qty = quantize_step_qty(pos.abs(), step)?;
            if qty <= Decimal::ZERO {
                continue;
            }
            let limit_px = protective_unwind_price(&book, is_buy, slip)?;
            let res = self
                .dispatch_leg(
                    leg,
                    is_buy,
                    qty,
                    limit_px,
                    OrderTimeInForce::Ioc,
                    true,
                    now_ms,
                )
                .await?;
            if res.status == VenueOrderStatus::UncertainTimeout {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                break;
            }
            let delta = if is_buy {
                res.filled_qty
            } else {
                -res.filled_qty
            };
            match leg {
                LegRole::Primary => p_inv += delta,
                LegRole::Hedge => h_inv += delta,
            }
        }
        self.core.reconcile_positions(p_inv, h_inv, 0, 0, now_ms);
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
                    if st.position_qty.abs() > self.dust_qty {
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
