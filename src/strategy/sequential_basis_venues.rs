use super::{
    EntropyLighterConfig, RuntimeEntropyMarketStatus, SequentialBasisEngine, SequentialLeg,
    SequentialOrderBudget, SequentialState,
};
use crate::order_budget::{BudgetPool, LighterTxType, OrderIntentClass};
use crate::strategy::basis_core::{BasisLegConstraints, NormalizedLegBook};
use crate::strategy::pair_basis::FxScaleTriple;
use aleph_domain::VenueId;
use anyhow::{Result, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Tri-state decision returned by a portfolio-level entry admission gate before Leg 1 dispatch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PortfolioEntryGateDecision {
    /// Admit the full candidate clip unchanged.
    Allow,
    /// Admit only if downsized to fit within `max_one_side_notional_usd` on the shared grid.
    AllowCapped(f64),
    /// Reject the entry.
    Block,
}

/// Borrowed candidate snapshot supplied to a portfolio-level entry gate.
#[derive(Clone, Copy)]
pub(crate) struct SequentialPortfolioEntryCand<'a> {
    pub(crate) candidate_usd: f64,
    pub(crate) conservative_usd: f64,
    pub(crate) min_executable_usd: Option<f64>,
    pub(crate) raw_edge_bp: f64,
    pub(crate) req_edge_bp: f64,
    pub(crate) vwap_raw_edge_bp: Option<f64>,
    pub(crate) direction_primary_buy: bool,
    pub(crate) qty: Decimal,
    pub(crate) primary_limit_px: Decimal,
    pub(crate) hedge_limit_px: Decimal,
    pub(crate) extra_px_floor: Option<Decimal>,
    pub(crate) passive_primary_limit_px: Option<Decimal>,
    pub(crate) primary_book: &'a NormalizedLegBook,
    pub(crate) hedge_book: &'a NormalizedLegBook,
}

/// Portfolio-level entry admission predicate evaluated before Leg 1 dispatch.
pub(crate) type PortfolioEntryAllowFn<'a> =
    &'a (dyn Fn(SequentialPortfolioEntryCand<'_>) -> PortfolioEntryGateDecision + 'a);

/// Optional portfolio-level admission and shared-budget gate evaluated before Leg 1 dispatch.
#[derive(Clone, Copy)]
pub(crate) struct SequentialEntryGate<'a> {
    pub(crate) external_budget_ok: bool,
    pub(crate) portfolio_entry_allow: Option<PortfolioEntryAllowFn<'a>>,
}

impl Default for SequentialEntryGate<'_> {
    fn default() -> Self {
        Self {
            external_budget_ok: true,
            portfolio_entry_allow: None,
        }
    }
}

impl EntropyLighterConfig {
    pub(super) fn primary_venue(&self) -> Result<(VenueId, &'static str)> {
        match self.hl_dex.as_str() {
            "io" => Ok((VenueId::ENTROPY, "entropy")),
            "xyz" => Ok((VenueId::TRADE_XYZ, "trade_xyz")),
            "arcus" => Ok((VenueId::ARCUS, "arcus")),
            dex => bail!("bad hl_dex '{dex}'"),
        }
    }
}

impl SequentialOrderBudget {
    /// Pure read-only check whether both enforced order-budget pools allow a new entry at `now_ms`.
    #[must_use]
    pub fn peek_entry_allowed(&self, now_ms: u64) -> bool {
        if self.entropy_enforced {
            let ord_ok = self.multi.pool(Self::ENTROPY_ORDERS_POOL).is_some_and(|p| {
                p.peek_admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                    .is_allowed()
            });
            let ip_ok = self.multi.pool(Self::ENTROPY_IP_POOL).is_some_and(|p| {
                p.peek_admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                    .is_allowed()
            });
            if !(ord_ok && ip_ok) {
                return false;
            }
        }
        if self.lighter_enforced {
            let lighter_ok = match self.multi.pool(Self::LIGHTER_STANDARD_POOL) {
                Some(BudgetPool::LighterStandard(l)) => l
                    .peek_admit_tx(
                        now_ms,
                        OrderIntentClass::RiskIncreasingEntry,
                        LighterTxType::CreateOrder,
                        1,
                    )
                    .is_allowed(),
                _ => false,
            };
            if !lighter_ok {
                return false;
            }
        }
        true
    }
}

impl SequentialBasisEngine {
    /// Pure read-only eligibility check for whether this engine is idle and permitted to open
    /// a risk-increasing entry at `now_ms` (state, venue policy, corporate action, and budgets).
    #[must_use]
    pub fn peek_competitor_entry_allowed(&self, now_ms: u64) -> bool {
        matches!(self.state, SequentialState::Idle)
            && matches!(self.entropy_policy, RuntimeEntropyMarketStatus::Normal)
            && self
                .corp_action
                .as_ref()
                .is_none_or(|g| !g.force_flat(now_ms as i64) && g.allows_open(now_ms as i64))
            && self.budget.peek_entry_allowed(now_ms)
    }

    #[must_use]
    pub fn peek_budget_entry_allowed(&self, now_ms: u64) -> bool {
        self.budget.peek_entry_allowed(now_ms)
    }

    pub(crate) fn venue_name_for(&self, leg: SequentialLeg) -> &str {
        let cfg = self.core.config();
        match leg {
            SequentialLeg::Entropy => &cfg.primary_venue_id,
            SequentialLeg::Lighter => &cfg.hedge_venue_id,
        }
    }

    /// Resolve an execution role to the venue of this configured market.
    pub fn venue_id_for(&self, leg: SequentialLeg) -> VenueId {
        match leg {
            SequentialLeg::Entropy => self.primary_venue_id,
            SequentialLeg::Lighter => VenueId::LIGHTER_CORE,
        }
    }

    /// Evaluate an optional portfolio-level entry admission gate and downsize `q` in place
    /// when [`PortfolioEntryGateDecision::AllowCapped`] is returned.
    /// Returns `Ok(was_downsized)` when admitted, or `Err(())` when blocked/fail-closed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_portfolio_entry_gate(
        &self,
        allow_fn: PortfolioEntryAllowFn<'_>,
        q: &mut Decimal,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        direction_entropy_buy: bool,
        entropy_limit_px: Decimal,
        lighter_limit_px: Decimal,
        leg1_px: Decimal,
        leg2_px: Decimal,
        is_post_only: bool,
        raw_edge_bp: f64,
        req_edge_bp: f64,
    ) -> std::result::Result<bool, ()> {
        let orig_q = *q;
        let cand_px = leg1_px.max(leg2_px).to_f64().unwrap_or(0.0);
        let candidate_usd = orig_q.to_f64().unwrap_or(f64::MAX) * cand_px;
        let extra_px_floor = Some(leg1_px.max(leg2_px));
        let passive_primary_limit_px =
            (is_post_only && self.config.first_leg == SequentialLeg::Entropy).then_some(leg1_px);
        let constraints = self.core.constraints();
        let cap_px = BasisLegConstraints::paired_entry_cap_px(
            entropy_book,
            lighter_book,
            direction_entropy_buy,
            entropy_limit_px,
            lighter_limit_px,
            extra_px_floor,
        );
        let conservative_usd = orig_q
            .checked_mul(cap_px)
            .and_then(|v| v.to_f64())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(f64::MAX);
        let min_executable_usd = constraints.min_executable_paired_entry_notional_usd(
            entropy_book,
            lighter_book,
            direction_entropy_buy,
            entropy_limit_px,
            lighter_limit_px,
            extra_px_floor,
            passive_primary_limit_px,
        );
        let vwap_raw_edge_bp =
            crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                entropy_book,
                lighter_book,
                direction_entropy_buy,
                entropy_limit_px,
                lighter_limit_px,
                orig_q,
            );
        let decision = allow_fn(SequentialPortfolioEntryCand {
            candidate_usd,
            conservative_usd,
            min_executable_usd,
            raw_edge_bp,
            req_edge_bp,
            vwap_raw_edge_bp,
            direction_primary_buy: direction_entropy_buy,
            qty: orig_q,
            primary_limit_px: entropy_limit_px,
            hedge_limit_px: lighter_limit_px,
            extra_px_floor,
            passive_primary_limit_px,
            primary_book: entropy_book,
            hedge_book: lighter_book,
        });
        match decision {
            PortfolioEntryGateDecision::Allow => Ok(false),
            PortfolioEntryGateDecision::AllowCapped(cap_usd) => {
                let Some(next_qty) = constraints.downsize_paired_entry_qty(
                    orig_q,
                    entropy_book,
                    lighter_book,
                    direction_entropy_buy,
                    entropy_limit_px,
                    lighter_limit_px,
                    extra_px_floor,
                    passive_primary_limit_px,
                    cap_usd,
                ) else {
                    return Err(());
                };
                *q = next_qty;
                Ok(next_qty < orig_q)
            }
            PortfolioEntryGateDecision::Block => Err(()),
        }
    }

    /// Rebase `Leg1Pending.paired_leg2_limit_px` when Leg 2 is primary (`Entropy`) and
    /// cross-stablecoin FX scales changed between Leg 1 dispatch (`old_scales`) and Leg 1
    /// terminal processing (`new_scales`), keeping `on_leg1_terminal`'s protective bound
    /// (`max`/`min`) in a single coherent FX unit.
    pub(crate) fn rebase_pending_leg2_primary_limit_fx(
        &mut self,
        old_scales: FxScaleTriple,
        new_scales: FxScaleTriple,
    ) {
        if old_scales == new_scales {
            return;
        }
        if let SequentialState::Leg1InFlight(ref mut pending) = self.state
            && pending.leg == SequentialLeg::Lighter
        {
            let leg2_is_buy = !pending.first_leg_is_buy;
            let old_s = old_scales.for_primary_side(leg2_is_buy);
            let new_s = new_scales.for_primary_side(leg2_is_buy);
            if old_s > Decimal::ZERO
                && new_s > Decimal::ZERO
                && let Some(rebased) = pending
                    .paired_leg2_limit_px
                    .checked_div(old_s)
                    .and_then(|native| native.checked_mul(new_s))
                && rebased > Decimal::ZERO
            {
                pending.paired_leg2_limit_px = rebased;
            }
        }
    }
}

impl SequentialLeg {
    /// Venue on the original Entropy × Lighter route. Multi-route callers use
    /// [`SequentialBasisEngine::venue_id_for`] with their configured engine.
    pub const fn venue_id(self) -> VenueId {
        match self {
            Self::Entropy => VenueId::ENTROPY,
            Self::Lighter => VenueId::LIGHTER_CORE,
        }
    }
}
