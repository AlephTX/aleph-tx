//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

use super::PairBasisCoordinator;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueAccountState, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::pair_basis::protective_unwind_price;
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::time::{Duration, Instant};

const MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;
const UNWIND_BOOK_FETCH_TIMEOUT_MS: u64 = 300;

/// Return a strictly monotonic `Instant` greater than `prev` (if any) so coalesced
/// `VerificationReads` rounds never collide with an earlier fence or fail with
/// `"account verification round superseded"`.
pub(crate) fn fresh_monotonic_fence(prev: Option<Instant>) -> Instant {
    let mut now = Instant::now();
    if let Some(p) = prev {
        while now <= p {
            std::hint::spin_loop();
            now = Instant::now();
        }
    }
    now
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

pub(in crate::strategy::pair_basis) struct ReduceOnlyLeg2Repricing {
    pub(in crate::strategy::pair_basis) dispatch_ms: u64,
    pub(in crate::strategy::pair_basis) repriced_px: Option<Decimal>,
    pub(in crate::strategy::pair_basis) live_book: Option<NormalizedLegBook>,
    pub(in crate::strategy::pair_basis) live_order: Option<super::metrics::LegQuoteOrder>,
    pub(in crate::strategy::pair_basis) live_admitted: bool,
    pub(in crate::strategy::pair_basis) sup_admitted: bool,
}

impl ReduceOnlyLeg2Repricing {
    pub(super) fn selected_book<'a>(
        &'a self,
        second_book: &'a NormalizedLegBook,
        second_order: super::metrics::LegQuoteOrder,
        now_ms: u64,
        supervised: Option<&'a (NormalizedLegBook, super::metrics::LegQuoteOrder, u64)>,
    ) -> (
        &'a NormalizedLegBook,
        super::metrics::LegQuoteOrder,
        u64,
        Option<&'a (NormalizedLegBook, super::metrics::LegQuoteOrder, u64)>,
    ) {
        if self.live_admitted
            && let (Some(b), Some(o)) = (self.live_book.as_ref(), self.live_order)
        {
            (b, o, self.dispatch_ms, None)
        } else if self.sup_admitted
            && let Some((b, o, ms)) = supervised
        {
            (b, *o, *ms, None)
        } else {
            (second_book, second_order, now_ms, supervised)
        }
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Post-Leg-1 fresh book fetch and strict admission-before-pricing repricing for `reduce_only`
    /// Leg-2 exits. Rejects regressed, conflicting, stale, or receipt-time future-skewed books
    /// BEFORE computing `protective_unwind_price`.
    pub(in crate::strategy::pair_basis) async fn resolve_reduce_only_leg2_repricing(
        &mut self,
        second_leg: LegRole,
        second_buy: bool,
        post_leg1_ms: u64,
        latest_ms: u64,
        sample_now: &impl Fn() -> u64,
        supervised_second: Option<&(NormalizedLegBook, super::metrics::LegQuoteOrder, u64)>,
    ) -> Result<ReduceOnlyLeg2Repricing> {
        let live_book = self
            .fetch_fresh_leg_book_for_unwind(second_leg, sample_now().max(post_leg1_ms))
            .await;
        let dispatch_ms = sample_now().max(latest_ms);
        let mut live_order = None;
        let mut live_admitted = false;
        if let Some(ref b) = live_book {
            let ord = if super::metrics::is_book_future_skewed_at_receipt(self.core.config(), b) {
                super::metrics::LegQuoteOrder::InvalidBook
            } else {
                super::metrics::observe_supervised_leg_book(
                    &mut self.core,
                    &mut self.book_order,
                    second_leg,
                    dispatch_ms,
                    b,
                )
            };
            live_order = Some(ord);
            live_admitted = super::metrics::is_exit_leg2_candidate_admissible(
                self.core.config(),
                &self.book_order,
                second_leg,
                b,
                ord,
                dispatch_ms,
            );
        }
        let sup_admitted = !live_admitted
            && supervised_second.is_some_and(|(sup_b, sup_ord, _)| {
                super::metrics::is_exit_leg2_candidate_admissible(
                    self.core.config(),
                    &self.book_order,
                    second_leg,
                    sup_b,
                    *sup_ord,
                    dispatch_ms,
                )
            });
        let cand_book = if live_admitted {
            live_book.as_ref()
        } else if sup_admitted {
            supervised_second.map(|(b, _, _)| b)
        } else {
            None
        };
        let repriced_px = cand_book
            .map(|b| protective_unwind_price(b, second_buy, self.cfg.orphan_unwind_slippage_bps))
            .transpose()?;
        Ok(ReduceOnlyLeg2Repricing {
            dispatch_ms,
            repriced_px,
            live_book,
            live_order,
            live_admitted,
            sup_admitted,
        })
    }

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

    /// Read the freshest available live book for `leg` right before pricing a `reduce_only` Leg-2
    /// or orphan unwind. Prefers zero-latency SHM (`try_read_fast_book`, zero REST calls) and
    /// bounds any async REST fallback so a slow exchange response cannot stall Leg-2 execution.
    pub(super) async fn fetch_fresh_leg_book_for_unwind(
        &self,
        leg: LegRole,
        now_ms: u64,
    ) -> Option<NormalizedLegBook> {
        self.fetch_fresh_leg_book_for_unwind_bounded(
            leg,
            now_ms,
            Duration::from_millis(UNWIND_BOOK_FETCH_TIMEOUT_MS),
        )
        .await
    }

    pub(in crate::strategy::pair_basis) async fn fetch_fresh_leg_book_for_unwind_bounded(
        &self,
        leg: LegRole,
        now_ms: u64,
        timeout: Duration,
    ) -> Option<NormalizedLegBook> {
        let fast = match leg {
            LegRole::Primary => self.primary.try_read_fast_book(now_ms),
            LegRole::Hedge => self.hedge.try_read_fast_book(now_ms),
        };
        if fast.is_some() {
            return fast;
        }
        let fut = async {
            match leg {
                LegRole::Primary => self.primary.fetch_book(now_ms).await.ok(),
                LegRole::Hedge => self.hedge.fetch_book(now_ms).await.ok(),
            }
        };
        tokio::time::timeout(timeout, fut).await.ok().flatten()
    }

    pub fn open_valuation_fresh_at(&self, now_ms: u64) -> bool {
        now_ms > 0
            && self
                .open_valuation_valid_window()
                .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
    }

    /// Mark this coordinator as requiring an authoritative dual-leg account read before new
    /// entries/scale-ins are allowed (e.g. after a shared-venue `429` skipped this slot in a
    /// portfolio reconcile sweep). Preserves any already-confirmed unplanned residual fast path.
    pub fn mark_reconcile_unverified(&mut self) {
        self.pending_reconcile_verification = true;
    }

    /// Reconcile authoritative positions from both venues using a live clock sampler.
    ///
    /// Guards against single-snapshot upstream REST glitches (e.g. an empty position map during
    /// a venue 500 outage) by requiring ONE immediate uncached confirmation read via
    /// [`VenuePort::fetch_account_since`] whenever a previously balanced slot suddenly shows an
    /// unplanned residual, and stamps `unplanned_residual_since_ms` AFTER network I/O finishes so
    /// reconcile RTT never consumes the `200 ms` ADL emergency-reduce SLA.
    pub async fn reconcile_from_venues_sampled<F: FnMut() -> u64>(
        &mut self,
        sample_now: F,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        let mut sweep_verify_fence = Instant::now();
        self.reconcile_from_venues_sampled_with_fence(sample_now, &mut sweep_verify_fence)
            .await
    }

    /// Reconcile authoritative venue positions while coalescing Read-1 verification queries across
    /// all slots sharing `sweep_verify_fence`. Whenever a slot triggers Read-2 uncached imbalance
    /// confirmation, `sweep_verify_fence` is advanced monotonically so trailing slots coalesce into
    /// the fresh Read-2 snapshot instead of failing with `"account verification round superseded"`.
    pub async fn reconcile_from_venues_sampled_with_fence<F: FnMut() -> u64>(
        &mut self,
        mut sample_now: F,
        sweep_verify_fence: &mut Instant,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        let fetch_now = sample_now();
        let mut latest_now = fetch_now;
        let (mut p_acct, mut h_acct) = if self.pending_position_confirmation
            || self.pending_reconcile_verification
        {
            let verify_fence = *sweep_verify_fence;
            let (vp_res, vh_res) = tokio::join!(
                self.primary.fetch_account_since(fetch_now, verify_fence),
                self.hedge.fetch_account_since(fetch_now, verify_fence)
            );
            match (vp_res, vh_res) {
                (Ok(p), Ok(h)) => (p, h),
                (Err(err), _) => {
                    self.pending_reconcile_verification = true;
                    return Err(err).context(
                        "failed to confirm primary venue account on pending confirmation",
                    );
                }
                (_, Err(err)) => {
                    self.pending_reconcile_verification = true;
                    return Err(err)
                        .context("failed to confirm hedge venue account on pending confirmation");
                }
            }
        } else {
            let (p_res, h_res) = tokio::join!(
                self.primary.fetch_account(fetch_now),
                self.hedge.fetch_account(fetch_now)
            );
            match (p_res, h_res) {
                (Ok(p), Ok(h)) => (p, h),
                (Err(err), _) => {
                    self.pending_reconcile_verification = true;
                    return Err(err).context("failed to query primary venue account");
                }
                (_, Err(err)) => {
                    self.pending_reconcile_verification = true;
                    return Err(err).context("failed to query hedge venue account");
                }
            }
        };
        if !(p_acct.is_authoritative && h_acct.is_authoritative) {
            self.pending_reconcile_verification = true;
            bail!("cannot reconcile from non-authoritative account state");
        }
        if p_acct.open_orders_count != 0 || h_acct.open_orders_count != 0 {
            self.halted = true;
            self.pending_reconcile_verification = true;
            bail!(
                "unexpected open orders during IOC reconciliation: primary={}, hedge={}",
                p_acct.open_orders_count,
                h_acct.open_orders_count
            );
        }
        let prev_residual = (self.core.inv_primary() + self.core.inv_hedge()).abs();
        let new_residual = (p_acct.position_qty + h_acct.position_qty).abs();
        if !self.pending_position_confirmation
            && prev_residual <= self.dust_qty
            && new_residual > self.dust_qty
        {
            self.pending_position_confirmation = true;
            tracing::warn!(
                pair_id = %self.cfg.pair_id,
                prev_primary = %self.core.inv_primary(),
                prev_hedge = %self.core.inv_hedge(),
                seen_primary = %p_acct.position_qty,
                seen_hedge = %h_acct.position_qty,
                "reconcile observed new unplanned imbalance; confirming with uncached venue read"
            );
            let verify_fence = fresh_monotonic_fence(Some(*sweep_verify_fence));
            *sweep_verify_fence = verify_fence;
            let verify_now = sample_now().max(latest_now);
            latest_now = verify_now;
            let (vp_res, vh_res) = tokio::join!(
                self.primary.fetch_account_since(verify_now, verify_fence),
                self.hedge.fetch_account_since(verify_now, verify_fence)
            );
            p_acct = vp_res.context("failed to confirm primary venue account on imbalance")?;
            h_acct = vh_res.context("failed to confirm hedge venue account on imbalance")?;
            ensure!(
                p_acct.is_authoritative && h_acct.is_authoritative,
                "cannot confirm imbalance from non-authoritative account state"
            );
            if p_acct.open_orders_count != 0 || h_acct.open_orders_count != 0 {
                self.halted = true;
                bail!(
                    "unexpected open orders during imbalance confirmation: primary={}, hedge={}",
                    p_acct.open_orders_count,
                    h_acct.open_orders_count
                );
            }
        }
        self.pending_position_confirmation = false;
        self.pending_reconcile_verification = false;
        let post_now = sample_now().max(latest_now);
        self.core
            .reconcile_positions(p_acct.position_qty, h_acct.position_qty, 0, 0, post_now);
        if !self.portfolio_managed_daily_loss {
            let total_eq = p_acct.equity_usd + h_acct.equity_usd;
            if let Err(err) = self.daily_loss.check(total_eq, utc_day_from_ms(post_now)) {
                self.halted = true;
                return Err(err);
            }
        }
        Ok((p_acct, h_acct))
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

    async fn flatten_with_prepared_positions(
        &mut self,
        now_ms: u64,
        p_prep: Result<Decimal>,
        h_prep: Result<Decimal>,
    ) -> (bool, Result<()>) {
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
            dispatched_any = true;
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
            return (dispatched_any, Err(err));
        }
        (dispatched_any, Ok(()))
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
        let cancels = self.cancel_orders_for_shutdown(now_ms, None).await;
        let accts = self.fetch_accounts_for_shutdown(now_ms, None).await;
        self.finalize_clean_shutdown_verification(now_ms, cancels, accts)
    }

    pub fn finalize_clean_shutdown_verification(
        &mut self,
        now_ms: u64,
        (c1, c2): (Result<usize>, Result<usize>),
        (a1, a2): (Result<VenueAccountState>, Result<VenueAccountState>),
    ) -> Result<()> {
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
