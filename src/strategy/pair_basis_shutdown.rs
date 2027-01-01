//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

#[path = "pair_basis_shutdown_budget.rs"]
mod budget;
#[path = "pair_basis_shutdown_flatten.rs"]
mod flatten;
#[path = "pair_basis_shutdown_passive.rs"]
mod passive;
#[path = "pair_basis_shutdown_pool.rs"]
mod pool;
#[path = "pair_basis_shutdown_proof.rs"]
mod proof;
pub(super) use super::reconcile::fresh_monotonic_fence;
pub(crate) use budget::{ShutdownBudget, SweepFences};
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
    // The two venue snapshots do not cover a request still in transit.
    // Never let a later flat observation erase an unresolved local write.
    fn check_shutdown_intents(&self) -> Result<()> {
        ensure!(
            !self.core.in_flight() && !self.has_pending_position_confirmation(),
            "shutdown has pending execution or position confirmation"
        );
        match self.journal.as_ref() {
            Some(j) => ensure!(
                j.unresolved_count() == 0,
                "shutdown has unresolved journal intents"
            ),
            None => ensure!(
                self.cfg.dry_run
                    || !(self.primary.requires_shutdown_journal()
                        || self.hedge.requires_shutdown_journal()),
                "shutdown missing execution journal"
            ),
        }
        Ok(())
    }

    /// Only for reporting paired observations on an omitted shutdown leg.
    /// Never conveys permission to submit, release an intent or restart.
    pub(crate) fn shutdown_has_undispatched_journal(&self) -> bool {
        !self.cfg.dry_run
            && !self.shutdown_state.dispatched
            && !self.shutdown_state.unverified
            && !self.shutdown_state.journal_error
            && self.journal.is_some()
            && self.check_shutdown_intents().is_ok()
    }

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
        cancels: (Result<usize>, Result<usize>),
        accounts: (Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> Result<()> {
        self.finalize_shutdown_round(now_ms, now_ms, cancels, accounts)
    }

    pub(crate) fn finalize_shutdown_round(
        &mut self,
        round_ms: u64,
        now_ms: u64,
        cancels: (Result<usize>, Result<usize>),
        accounts: (Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> Result<()> {
        self.finalize_shutdown_with_cleanup(round_ms, now_ms, cancels, accounts, None)
    }

    // Use exactly the same checks before disarming account protection and
    // before persisting CleanShutdown. Neither pass performs venue I/O.
    pub(crate) fn shutdown_round_failures(
        &self,
        round_ms: u64,
        now_ms: u64,
        (c1, c2): &(Result<usize>, Result<usize>),
        (a1, a2): &(Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> Vec<String> {
        let mut failures: Vec<String> = Vec::new();
        if self.shutdown_state.journal_error {
            failures.push("journal failure".to_owned());
        }
        if let Err(err) = self.check_shutdown_intents() {
            failures.push(err.to_string());
        }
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
                    if st.observed_at_ms == 0 || !(round_ms..=now_ms).contains(&st.observed_at_ms) {
                        failures.push(format!("{label}_account_outside_shutdown_round"));
                    }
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
        failures
    }

    pub(crate) fn finalize_shutdown_with_cleanup(
        &mut self,
        round_ms: u64,
        now_ms: u64,
        cancels: (Result<usize>, Result<usize>),
        accounts: (Result<VenueAccountState>, Result<VenueAccountState>),
        cleanup_failure: Option<&'static str>,
    ) -> Result<()> {
        self.route
            .end_deferral(now_ms, &self.cfg.pair_id, "shutdown");
        ensure!(
            !self.shutdown_state.journal_error,
            "shutdown_unverified: journal failure"
        );
        let mut failures = self.shutdown_round_failures(round_ms, now_ms, &cancels, &accounts);
        if let Some(reason) = cleanup_failure {
            failures.push(reason.to_owned());
        }
        let unresolved = self
            .journal
            .as_ref()
            .map_or(0, ExecutionJournal::unresolved_count);
        let journal_ns = JournalNs(now_ms.saturating_mul(1_000_000));
        if !failures.is_empty() {
            // Only annotate an already failed stop. A late WS frame cannot
            // reconcile the intent, change AE43, or authorize a dependent leg.
            if let Some((leg, query, first)) = self.shutdown_state.fenced.as_deref() {
                use crate::runtime::venue_port::{FencedObservation, LegRole};
                let port: &dyn VenuePort = match leg {
                    LegRole::Primary => &self.primary,
                    LegRole::Hedge => &self.hedge,
                };
                let last = port.observe_fenced_ioc(query);
                failures.push(format!(
                    "arcus_fenced_ws_observation_only:{}:{}:{}",
                    leg.as_str(),
                    FencedObservation::label(*first),
                    FencedObservation::label(last)
                ));
            }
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
