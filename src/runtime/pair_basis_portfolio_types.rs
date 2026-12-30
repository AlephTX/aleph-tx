//! Public report and risk-cap policy types for [`super::run_guarded_portfolio_loop_with_policy`].

use super::config::{PortfolioFlatRankingMode, PortfolioNotionalCapBasis};
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::pair_basis::PairBasisMetrics;
use serde::Serialize;

/// Deterministic summary for one slot inside a guarded portfolio session.
#[derive(Debug, Clone, Serialize)]
pub struct PortfolioLiveSlotReport {
    pub pair_id: String,
    pub final_primary_position: String,
    pub final_hedge_position: String,
    pub clean_shutdown_verified: bool,
    pub metrics: PairBasisMetrics,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioLiveSessionReport {
    pub portfolio_id: String,
    pub dry_run: bool,
    pub expected_pair_count: usize,
    pub pair_count: usize,
    pub session_started: bool,
    pub portfolio_max_notional_usd: f64,
    pub stop_reason: String,
    pub all_clean_shutdown_verified: bool,
    pub full_portfolio_flat_verified: bool,
    pub pairs: Vec<PortfolioLiveSlotReport>,
}

/// Portfolio-wide and per-venue entry risk ceilings for [`super::run_guarded_portfolio_loop_with_caps`].
#[derive(Debug, Clone, Copy)]
pub struct PortfolioRiskCaps {
    pub portfolio_max_notional_usd: f64,
    pub max_venue_margin_util: f64,
    pub max_venue_leverage: f64,
}

/// Extended runtime policy for [`super::run_guarded_portfolio_loop_with_policy`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PortfolioLoopPolicy {
    pub notional_cap_basis: PortfolioNotionalCapBasis,
    pub flat_ranking_mode: PortfolioFlatRankingMode,
    pub funding_carry_ranking: FundingCarryRankingConfig,
}

impl PortfolioRiskCaps {
    #[must_use]
    pub fn from_max_notional(portfolio_max_notional_usd: f64) -> Self {
        Self {
            portfolio_max_notional_usd,
            max_venue_margin_util: 1.0,
            max_venue_leverage: 100.0,
        }
    }
}
