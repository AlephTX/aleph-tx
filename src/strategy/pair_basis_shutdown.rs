//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

#[path = "pair_basis_shutdown_budget.rs"]
mod budget;
#[path = "pair_basis_shutdown_flatten.rs"]
mod flatten;
#[path = "pair_basis_shutdown_proof.rs"]
mod proof;
pub(super) use super::reconcile::fresh_monotonic_fence;
pub(crate) use budget::ShutdownBudget;
pub(crate) use flatten::MIN_FLATTEN_SLIPPAGE_BPS;
pub(super) use proof::StopState;

#[cfg(test)]
pub(crate) use flatten::safe_single_leg_flatten_qty;

use super::PairBasisCoordinator;
use crate::runtime::venue_port::{VenueAccountState, VenuePort};
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use std::time::Instant;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub async fn cancel_orders_for_shutdown(
        &self,
        now_ms: u64,
        cancel_fence: Option<Instant>,
    ) -> (Result<usize>, Result<usize>) {
        if self.cfg.dry_run {
            return (Ok(0), Ok(0));
        }
        if let Some(fence) = cancel_fence {
            tokio::join!(
                self.primary.cancel_all_since(now_ms, fence),
                self.hedge.cancel_all_since(now_ms, fence)
            )
        } else {
            tokio::join!(self.primary.cancel_all(), self.hedge.cancel_all())
        }
    }

    pub async fn fetch_accounts_for_shutdown(
        &self,
        now_ms: u64,
        verify_fence: Option<Instant>,
    ) -> (Result<VenueAccountState>, Result<VenueAccountState>) {
        if let Some(fence) = verify_fence {
            tokio::join!(
                self.primary.fetch_account_since(now_ms, fence),
                self.hedge.fetch_account_since(now_ms, fence)
            )
        } else {
            tokio::join!(
                self.primary.fetch_account(now_ms),
                self.hedge.fetch_account(now_ms)
            )
        }
    }

    /// Strict fail-closed shutdown verification across ANY two venues.
    ///
    /// Never reuses cached zero state: requires FRESH authoritative account queries from BOTH
    /// venues proving zero open orders, zero position, and zero unresolved journal intents.
    pub async fn verify_clean_shutdown(&mut self, now_ms: u64) -> Result<()> {
        self.verify_clean_shutdown_since(now_ms, None).await
    }

    pub(crate) async fn verify_clean_shutdown_since(
        &mut self,
        now_ms: u64,
        prev_fence: Option<Instant>,
    ) -> Result<()> {
        let fence = fresh_monotonic_fence(prev_fence);
        let cancels = self.cancel_orders_for_shutdown(now_ms, Some(fence)).await;
        let accts = self
            .fetch_accounts_for_shutdown(now_ms, Some(fresh_monotonic_fence(Some(fence))))
            .await;
        self.finalize_clean_shutdown_verification(now_ms, cancels, accts)
    }

    pub fn finalize_clean_shutdown_verification(
        &mut self,
        now_ms: u64,
        (c1, c2): (Result<usize>, Result<usize>),
        (a1, a2): (Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> Result<()> {
        self.route
            .end_deferral(now_ms, &self.cfg.pair_id, "shutdown");
        ensure!(
            !self.shutdown_state.journal_error,
            "shutdown_unverified: journal failure"
        );
        let mut failures: Vec<String> = Vec::new();
        if self.shutdown_state.unverified {
            failures.push("uncertain_shutdown_dispatch".to_owned());
        }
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
        if !self.cfg.dry_run {
            self.core
                .reconcile_positions(Decimal::ZERO, Decimal::ZERO, 0, 0, now_ms);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "pair_basis_shutdown_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "pair_basis_shutdown_outage_tests.rs"]
mod outage_tests;
