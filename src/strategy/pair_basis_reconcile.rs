//! Live-clock account reconciliation, reduce-only Leg-2 repricing, and unwind book fetching
//! for [`PairBasisCoordinator`].

use super::PairBasisCoordinator;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueOrderResult, VenuePort, looks_like_transient_outage,
    verification_error,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::protective_unwind_price;
use anyhow::{Result, bail, ensure};
use std::time::{Duration, Instant};

/// Only a successful, unchanged, exactly matched first read of a held
/// portfolio slot can be continued across a cooperative stop. Never create
/// this receipt for an error, a cooldown skip, or an imbalance.
pub(super) struct DeferredHeldRead {
    finished: Instant,
    observed_ms: u64,
    seq: u64,
    primary: rust_decimal::Decimal,
    hedge: rust_decimal::Decimal,
}

const UNWIND_BOOK_FETCH_TIMEOUT_MS: u64 = 300;

/// Keep failures from both completed reads. Never retain the underlying
/// exchange error, which may include an account URL or a response body.
#[derive(Debug)]
pub(crate) struct ReconcileReadError {
    phase: &'static str,
    pub(crate) legs: [Option<String>; 2],
}

impl std::fmt::Display for ReconcileReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed", self.phase)?;
        for (leg, failure) in ["primary", "hedge"].into_iter().zip(&self.legs) {
            if let Some(detail) = failure {
                write!(f, ", {leg} {detail}")?;
            }
        }
        Ok(())
    }
}
impl std::error::Error for ReconcileReadError {}

fn account_pair(
    phase: &'static str,
    reads: (Result<VenueAccountState>, Result<VenueAccountState>),
) -> Result<(VenueAccountState, VenueAccountState)> {
    match reads {
        (Ok(p), Ok(h)) => Ok((p, h)),
        (p, h) => Err(ReconcileReadError {
            phase,
            legs: [p, h].map(|r| {
                r.err().map(|e| {
                    let safe = verification_error(&e);
                    if safe == "account verification read failed"
                        && looks_like_transient_outage(&format!("{e:#}"))
                    {
                        "account verification temporarily unavailable".into()
                    } else {
                        safe
                    }
                })
            }),
        }
        .into()),
    }
}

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

pub(in crate::strategy::pair_basis) struct ReduceOnlyLeg2Repricing {
    pub(in crate::strategy::pair_basis) dispatch_ms: u64,
    pub(in crate::strategy::pair_basis) repriced_px: Option<rust_decimal::Decimal>,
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
        self.discard_deferred_held_read();
        self.pending_reconcile_verification = true;
    }

    /// Invalidate only the option to finish this first read during shutdown.
    /// Keep all pending confirmations and normal sweep retry policy intact.
    pub(crate) fn discard_deferred_held_read(&mut self) {
        self.deferred_held_read = None;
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
        sample_now: F,
        sweep_verify_fence: &mut Instant,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        self.reconcile_account_round(sample_now, sweep_verify_fence, false)
            .await
    }

    /// An unchanged-looking account may have been captured before an external reduction.
    /// The portfolio defers accepting a balanced held slot until a second, shared round.
    pub(crate) async fn reconcile_account_round<F: FnMut() -> u64>(
        &mut self,
        mut sample_now: F,
        sweep_verify_fence: &mut Instant,
        recheck_held: bool,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        // A new attempt supersedes any earlier deferred first read, even
        // if this attempt is cancelled before it receives a response.
        self.discard_deferred_held_read();
        let fetch_now = sample_now();
        let mut latest_now = fetch_now;
        anyhow::ensure!(
            !self.has_active_passive_exit(),
            "cannot reconcile slot with active passive exit"
        );
        let (phase, reads) =
            if self.pending_position_confirmation || self.pending_reconcile_verification {
                let verify_fence = *sweep_verify_fence;
                (
                    "pending account confirmation",
                    tokio::join!(
                        self.primary.fetch_account_since(fetch_now, verify_fence),
                        self.hedge.fetch_account_since(fetch_now, verify_fence)
                    ),
                )
            } else {
                (
                    "account query",
                    tokio::join!(
                        self.primary.fetch_account(fetch_now),
                        self.hedge.fetch_account(fetch_now)
                    ),
                )
            };
        let (mut p_acct, mut h_acct) = account_pair(phase, reads)
            .inspect_err(|_| self.pending_reconcile_verification = true)?;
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
        let was_pending = self.pending_position_confirmation;
        let prev_residual = (self.core.inv_primary() + self.core.inv_hedge()).abs();
        let new_residual = (p_acct.position_qty + h_acct.position_qty).abs();
        let suspected = prev_residual <= self.dust_qty && new_residual > self.dust_qty;
        if recheck_held
            && self.has_open_position()
            && !was_pending
            && !suspected
            && prev_residual <= self.dust_qty
        {
            // Do not commit a possible false-flat or reset the holding clock. The
            // follow-up goes through the ordinary fresh + independent ADL confirmation.
            let transferable = self.portfolio_managed_daily_loss
                && !self.pending_reconcile_verification
                && !self.core.in_flight()
                && !self.halted
                && !self.cfg.dry_run
                && self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.unresolved_count() == 0)
                && fetch_now != 0
                && p_acct.observed_at_ms == fetch_now
                && h_acct.observed_at_ms == fetch_now
                && p_acct.position_qty == self.core.inv_primary()
                && h_acct.position_qty == self.core.inv_hedge()
                && !p_acct.position_qty.is_zero()
                && p_acct.position_qty == -h_acct.position_qty;
            self.mark_reconcile_unverified();
            if transferable {
                self.deferred_held_read = Some(DeferredHeldRead {
                    finished: Instant::now(),
                    observed_ms: fetch_now,
                    seq: self.seq_counter,
                    primary: p_acct.position_qty,
                    hedge: h_acct.position_qty,
                });
            }
            return Ok((p_acct, h_acct));
        }
        if !was_pending && suspected {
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
            (p_acct, h_acct) = account_pair("imbalance confirmation", (vp_res, vh_res))?;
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
        let post_now = sample_now().max(latest_now);
        self.commit_reconcile_round(
            p_acct,
            h_acct,
            post_now,
            (suspected || was_pending).then_some((fetch_now, (!was_pending).then_some(latest_now))),
        )?;
        Ok((p_acct, h_acct))
    }

    /// Complete the ordinary held-slot second read with the shared,
    /// post-cancel account round. The caller has already checked both
    /// timestamps, authority, cancellations, domain fences and open orders.
    pub(super) fn finish_deferred_held_read(
        &mut self,
        fence: Instant,
        round_ms: u64,
        now_ms: u64,
        primary: VenueAccountState,
        hedge: VenueAccountState,
    ) -> Result<()> {
        let Some(first) = self.deferred_held_read.take() else {
            return Ok(());
        };
        ensure!(
            self.pending_reconcile_verification
                && !self.pending_position_confirmation
                && !self.core.in_flight()
                && self.seq_counter == first.seq
                && self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.unresolved_count() == 0)
                && fence > first.finished
                && first.observed_ms <= round_ms
                && self.core.inv_primary() == first.primary
                && self.core.inv_hedge() == first.hedge
                && primary.position_qty == first.primary
                && hedge.position_qty == first.hedge,
            "interrupted held-slot recheck lacks matching independent read"
        );
        self.commit_reconcile_round(primary, hedge, now_ms, None)
    }

    fn commit_reconcile_round(
        &mut self,
        p_acct: VenueAccountState,
        h_acct: VenueAccountState,
        post_now: u64,
        imbalance: Option<(u64, Option<u64>)>,
    ) -> Result<()> {
        self.pending_position_confirmation = false;
        self.pending_reconcile_verification = false;
        self.core
            .reconcile_positions(p_acct.position_qty, h_acct.position_qty, 0, 0, post_now);
        if !self.has_open_position() {
            self.route
                .end_deferral(post_now, &self.cfg.pair_id, "reconciled_flat");
        }
        if let Some((fetch_now, detected_ms)) = imbalance {
            tracing::info!(pair_id=%self.cfg.pair_id, read_started_ms=fetch_now,
                detected_ms, verified_ms=post_now,
                confirmed_since_ms=self.confirmed_unplanned_residual_since_ms(),
                "pair_basis_imbalance_verification");
        }
        if !self.portfolio_managed_daily_loss {
            let total_eq = p_acct.equity_usd + h_acct.equity_usd;
            if let Err(err) = self.daily_loss.check(total_eq, utc_day_from_ms(post_now)) {
                self.halted = true;
                return Err(err);
            }
        }
        Ok(())
    }
}
