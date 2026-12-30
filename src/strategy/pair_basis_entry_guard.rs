//! Read-only pre-dispatch revalidation of a new pair's first order.
//!
//! Never re-run the strategy or apply entry admission to hedges, exits, or emergency reductions.

use super::super::super::market_meta::{EntryMarketMetaDecision, revalidate_entry_market_meta};
use super::super::*;
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::{BasisCoreConfig, NormalizedLegBook};

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotValuation {
    pub(crate) open_notional_usd: f64,
    pub(crate) valid_window: Option<(u64, u64)>,
}

#[derive(Clone, Copy)]
pub(in super::super::super) struct Inputs {
    pub now_ms: u64,
    pub regime: SessionRegime,
    pub fx: Option<FxQuote>,
}

pub(in super::super::super) type Sample<'a> = dyn FnMut(&PairCapabilityAudit) -> Inputs + Send + 'a;
pub(in super::super::super) type BlockCheck<'a> =
    dyn FnMut(u64, SlotValuation) -> Option<&'static str> + Send + 'a;

pub(in super::super::super) struct Guard<'a> {
    pub(in super::super::super) decision: Inputs,
    pub(in super::super::super) slot_valuation: SlotValuation,
    pub(in super::super::super) sample: &'a mut Sample<'a>,
    pub(in super::super::super) check_blocked: &'a mut BlockCheck<'a>,
    pub(in super::super::super) primary: &'a NormalizedLegBook,
    pub(in super::super::super) hedge: &'a NormalizedLegBook,
    pub(in super::super) admission: metrics::BookAdmission,
    pub(in super::super::super) second_leg: LegRole,
    pub(in super::super::super) market_meta: EntryMarketMetaDecision,
}

#[derive(Debug, thiserror::Error)]
#[error("undispatched order: {reason}")]
pub(in super::super::super) struct Blocked {
    pub reason: String,
    pub(super) now_ms: u64,
}

impl Guard<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check(
        &mut self,
        cfg: &PairBasisConfig,
        core: &BasisCoreConfig,
        audit: &PairCapabilityAudit,
        risk_scale: f64,
        cooldown_until_ms: u64,
        primary_port: &dyn VenuePort,
        hedge_port: &dyn VenuePort,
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
        let (second_eff_rx, second_source_ms) = match self.second_leg {
            LegRole::Primary => (primary_eff_rx, self.primary.source_ms),
            LegRole::Hedge => (hedge_eff_rx, self.hedge.source_ms),
        };
        if let Some(reason) = super::super::super::leg2_guard::leg2_entry_revalidation_block(
            cfg,
            now_ms,
            second_eff_rx,
            second_source_ms,
        ) {
            return Err(deny(reason));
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
        let (primary_funding, hedge_funding) = if cfg.market_meta.funding_settlement.enabled {
            (
                primary_port.try_read_funding_sample(now_ms),
                hedge_port.try_read_funding_sample(now_ms),
            )
        } else {
            (None, None)
        };
        if let Some(reason) = revalidate_entry_market_meta(
            &cfg.market_meta,
            cfg.max_venue_clock_skew_ms,
            now_ms,
            self.primary,
            self.hedge,
            self.market_meta,
            primary_funding,
            hedge_funding,
            primary_port.try_read_oracle_sample(now_ms),
            hedge_port.try_read_oracle_sample(now_ms),
        ) {
            return Err(deny(reason));
        }
        Ok(())
    }
}
