//! Read-only revalidation of a new pair's first order. Never re-run the strategy
//! or apply entry admission to hedges, exits, or emergency reductions.

use super::*;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook, session_regime_at};
use aleph_domain::{Clock, JournalNs};
use aleph_exec::journal::ExecutionJournalRecord as Record;

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotValuation {
    pub(crate) open_notional_usd: f64,
    pub(crate) valid_window: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
pub(super) struct Inputs {
    pub now_ms: u64,
    pub regime: SessionRegime,
    pub fx: Option<FxQuote>,
}

pub(super) type Sample<'a> = dyn FnMut(&PairCapabilityAudit) -> Inputs + Send + 'a;
pub(super) type BlockCheck<'a> = dyn FnMut(u64, SlotValuation) -> Option<&'static str> + Send + 'a;

pub(in super::super) struct Guard<'a> {
    pub(super) decision: Inputs,
    pub(super) slot_valuation: SlotValuation,
    pub(super) sample: &'a mut Sample<'a>,
    pub(super) check_blocked: &'a mut BlockCheck<'a>,
    pub(super) primary: &'a NormalizedLegBook,
    pub(super) hedge: &'a NormalizedLegBook,
    pub(super) admission: metrics::BookAdmission,
}

#[derive(Debug, thiserror::Error)]
#[error("undispatched entry: {reason}")]
pub(super) struct Blocked {
    pub reason: String,
    now_ms: u64,
}

impl Guard<'_> {
    fn check(
        &mut self,
        cfg: &PairBasisConfig,
        core: &BasisCoreConfig,
        audit: &PairCapabilityAudit,
        risk_scale: f64,
        cooldown_until_ms: u64,
    ) -> Result<(), Blocked> {
        let current = (self.sample)(audit);
        let now_ms = current.now_ms;
        let deny = |reason: &str| Blocked {
            reason: reason.to_owned(),
            now_ms,
        };
        if let Some(reason) = (self.check_blocked)(now_ms, self.slot_valuation) {
            return Err(deny(reason));
        }
        if now_ms < self.decision.now_ms || current.regime != self.decision.regime {
            return Err(deny("entry_clock_or_session_changed"));
        }
        if risk_scale <= 0.0 {
            return Err(deny("daily_loss_halted"));
        }
        if now_ms < cooldown_until_ms {
            return Err(deny("orphan_unwind_cooldown"));
        }
        if let Some(reason) = core.book_problem(now_ms, self.primary, self.hedge) {
            return Err(deny(reason));
        }
        let primary_eff_rx = self.admission.primary_effective_receipt_ms.unwrap_or(0);
        let hedge_eff_rx = self.admission.hedge_effective_receipt_ms.unwrap_or(0);
        for (eff_receipt_ms, max_age_ms, reason) in [
            (
                primary_eff_rx,
                core.max_primary_book_age_ms,
                "stale_primary_book",
            ),
            (hedge_eff_rx, core.max_hedge_book_age_ms, "stale_hedge_book"),
        ] {
            if eff_receipt_ms == 0
                || eff_receipt_ms > now_ms
                || now_ms.saturating_sub(eff_receipt_ms) > max_age_ms
            {
                return Err(deny(reason));
            }
        }
        if !self
            .admission
            .hedge_valuation_valid_window
            .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
        {
            return Err(deny("stale_hedge_valuation"));
        }
        let limits = &cfg.toxicity_guard;
        if limits.enabled {
            for (limit, eff_receipt_ms, reason) in [
                (
                    limits.max_entry_primary_age_ms,
                    primary_eff_rx,
                    "toxicity_stale_entry_primary",
                ),
                (
                    limits.max_entry_hedge_age_ms,
                    hedge_eff_rx,
                    "toxicity_stale_entry_hedge",
                ),
            ] {
                if limit > 0 && now_ms.saturating_sub(eff_receipt_ms) > limit {
                    return Err(deny(reason));
                }
            }
        }
        if audit.requires_cross_stablecoin_peg {
            if current.fx != self.decision.fx {
                return Err(deny("entry_fx_changed"));
            }
            if let Some(reason) = cfg
                .resolve_fx_scale(true, current.fx, now_ms)
                .map_err(|_| deny("invalid_cross_stablecoin_fx"))?
                .1
            {
                return Err(deny(&reason));
            }
        }
        Ok(())
    }
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(super) async fn fetch_both_books_or_hold(
        &mut self,
        decision_now: &impl Fn() -> u64,
    ) -> std::result::Result<(NormalizedLegBook, NormalizedLegBook), String> {
        let fetch_ms = decision_now();
        let (p_book_res, h_book_res) = tokio::join!(
            self.primary.fetch_book(fetch_ms),
            self.hedge.fetch_book(fetch_ms)
        );
        let raw_primary = match p_book_res {
            Ok(book) => book,
            Err(err) => {
                if let Ok(hedge_book) = h_book_res {
                    let h_now = decision_now();
                    if let (_, Some(hm)) = metrics::record_surviving_hedge_quote(
                        self.core.config(),
                        h_now,
                        &hedge_book,
                        &mut self.book_order,
                    ) {
                        self.core.record_hedge_mid_sample(h_now, hm);
                    }
                }
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                return Err(format!("primary_book_error:{err}"));
            }
        };
        let hedge_book = match h_book_res {
            Ok(book) => book,
            Err(err) => {
                metrics::record_primary_quote(
                    self.core.config(),
                    decision_now(),
                    &raw_primary,
                    &mut self.book_order.primary_quote,
                );
                self.core.reset_persist();
                self.metrics.book_errors += 1;
                return Err(format!("hedge_book_error:{err}"));
            }
        };
        Ok((raw_primary, hedge_book))
    }

    pub(crate) async fn step_live(
        &mut self,
        clock: &impl Clock,
        fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        mut blocked: impl FnMut(u64) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_live_with_valuation(clock, fx, move |ts, _| blocked(ts))
            .await
    }

    pub(crate) async fn step_live_with_valuation(
        &mut self,
        clock: &impl Clock,
        mut fx: impl FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
        mut blocked: impl FnMut(u64, SlotValuation) -> Option<&'static str> + Send,
    ) -> Result<PairStepOutcome> {
        self.step_sampled(
            || clock.now_unix_ms(),
            &mut |audit| {
                let now_ms = clock.now_unix_ms();
                Inputs {
                    now_ms,
                    regime: session_regime_at(now_ms),
                    fx: if audit.requires_cross_stablecoin_peg {
                        fx(&audit.primary_settlement, &audit.hedge_settlement, now_ms)
                    } else {
                        None
                    },
                }
            },
            &mut blocked,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(in super::super) async fn dispatch_leg(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        tif: OrderTimeInForce,
        reduce_only: bool,
        now_ms: u64,
        mut entry: Option<Guard<'_>>,
    ) -> Result<VenueOrderResult> {
        ensure!(
            matches!(purpose, OrderPurpose::Entry) == entry.is_some(),
            "entry guard mismatch"
        );
        let epoch = self
            .journal
            .as_ref()
            .map_or(1, ExecutionJournal::session_epoch);
        let seq = self
            .seq_counter
            .checked_add(1)
            .context("pair sequence exhausted")?;
        let client_order_id = self.namespace.client_id(epoch, leg, purpose, seq)?;
        self.seq_counter = seq;
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
        };
        let port: &dyn VenuePort = match leg {
            LegRole::Primary => &self.primary,
            LegRole::Hedge => &self.hedge,
        };
        let mut append = |record: &Record| {
            if let Some(journal) = &mut self.journal {
                journal.append(record)?;
            }
            Ok(())
        };
        super::super::dispatch::submit_journaled(port, &req, now_ms, |record| {
            let Some(gate) = entry
                .as_mut()
                .filter(|_| matches!(record, Record::IntentPendingCreate { .. }))
            else {
                return append(&record);
            };
            let mut check = || {
                gate.check(
                    &self.cfg,
                    self.core.config(),
                    &self.audit,
                    self.daily_loss.risk_scale(),
                    self.entry_cooldown_until_ms,
                )
            };
            check()?;
            append(&record)?;
            // Still inside the synchronous pre-send callback. If cancellation cannot
            // be persisted, propagate the journal failure and keep the intent unresolved.
            if let Err(block) = check() {
                append(&Record::IntentCancelledLocally {
                    client_id: req.client_order_id.clone(),
                    reason: block.reason.clone(),
                    journal_ns: JournalNs(block.now_ms.saturating_mul(1_000_000)),
                })?;
                return Err(block.into());
            }
            Ok(())
        })
        .await
        .with_context(|| {
            format!(
                "{} venue ({}) submit_order failed",
                leg.as_str(),
                port.spec().venue
            )
        })
    }
}
