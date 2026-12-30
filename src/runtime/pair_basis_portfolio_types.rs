//! Public report and risk-cap policy types for [`super::run_guarded_portfolio_loop_with_policy`].

use super::config::{PortfolioFlatRankingMode, PortfolioNotionalCapBasis};
use crate::runtime::venue_port::PairCapabilityAudit;
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::pair_basis::PairBasisMetrics;
use serde::Serialize;
use std::collections::BTreeMap;

/// Read-only shadow sweep options shared by `--shadow` and `--portfolio-shadow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowOptions {
    pub duration_secs: u64,
    pub poll_ms: u64,
    /// Explicit diagnostic-only override substituting 1:1 FX at decision time; never readiness-eligible.
    pub assume_fx_parity: bool,
}

impl Default for ShadowOptions {
    fn default() -> Self {
        Self {
            duration_secs: 15,
            poll_ms: 200,
            assume_fx_parity: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SingleShadowReport {
    pub pair_id: String,
    pub primary: String,
    pub hedge: String,
    pub duration_secs: u64,
    pub fx_source: String,
    pub assume_fx_parity: bool,
    pub valid_observations: u64,
    pub readiness_eligible: bool,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub last_fx_block_reason: Option<String>,
    pub audit: PairCapabilityAudit,
    pub metrics: PairBasisMetrics,
    pub primary_shm_hits: u64,
    pub primary_rest_fallbacks: u64,
    pub hedge_shm_hits: u64,
    pub hedge_rest_fallbacks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioShadowSlotReport {
    pub pair_id: String,
    pub primary: String,
    pub hedge: String,
    pub rt_taker_fee_bps: f64,
    pub best_edge_bp: f64,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub last_fx_block_reason: Option<String>,
    pub budget_block_reasons: BTreeMap<String, u64>,
    pub metrics: PairBasisMetrics,
    pub primary_shm_hits: u64,
    pub primary_rest_fallbacks: u64,
    pub hedge_shm_hits: u64,
    pub hedge_rest_fallbacks: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioShadowReport {
    pub portfolio_id: String,
    pub pair_count: usize,
    pub duration_secs: u64,
    pub fx_source: String,
    pub assume_fx_parity: bool,
    pub total_valid_observations: u64,
    pub readiness_eligible: bool,
    pub total_signals_enter: u64,
    #[serde(default)]
    pub total_imminent_funding_exits_emitted: u64,
    #[serde(default)]
    pub total_imminent_funding_passive_preempts: u64,
    #[serde(default)]
    pub total_cap_rotation_exits_emitted: u64,
    pub total_fx_blocks: u64,
    pub fx_block_reasons: BTreeMap<String, u64>,
    pub total_budget_blocks: u64,
    pub budget_block_reasons: BTreeMap<String, u64>,
    pub total_shm_hits: u64,
    pub total_rest_fallbacks: u64,
    pub pairs: Vec<PortfolioShadowSlotReport>,
}

pub(crate) fn build_portfolio_shadow_report(
    portfolio_id: &str,
    duration_secs: u64,
    fx_source: &str,
    assume_fx_parity: bool,
    mut pairs: Vec<PortfolioShadowSlotReport>,
) -> PortfolioShadowReport {
    let mut total_signals_enter = 0_u64;
    let mut total_imminent_funding_exits_emitted = 0_u64;
    let mut total_imminent_funding_passive_preempts = 0_u64;
    let mut total_cap_rotation_exits_emitted = 0_u64;
    let mut total_valid_observations = 0_u64;
    let mut total_fx_blocks = 0_u64;
    let mut total_fx_block_reasons = BTreeMap::<String, u64>::new();
    let mut total_budget_blocks = 0_u64;
    let mut total_budget_block_reasons = BTreeMap::<String, u64>::new();
    let mut total_shm_hits = 0_u64;
    let mut total_rest_fallbacks = 0_u64;
    for slot in &pairs {
        total_signals_enter += slot.metrics.signals_enter;
        total_imminent_funding_exits_emitted += slot.metrics.imminent_funding_exits_emitted;
        total_imminent_funding_passive_preempts += slot.metrics.imminent_funding_passive_preempts;
        total_cap_rotation_exits_emitted += slot.metrics.cap_rotation_exits_emitted;
        total_valid_observations += slot.metrics.valid_observations;
        total_fx_blocks += slot.metrics.fx_blocks;
        for (reason, count) in &slot.fx_block_reasons {
            *total_fx_block_reasons.entry(reason.clone()).or_insert(0) += *count;
        }
        for (reason, count) in &slot.budget_block_reasons {
            total_budget_blocks += *count;
            *total_budget_block_reasons
                .entry(reason.clone())
                .or_insert(0) += *count;
        }
        total_shm_hits += slot.primary_shm_hits + slot.hedge_shm_hits;
        total_rest_fallbacks += slot.primary_rest_fallbacks + slot.hedge_rest_fallbacks;
    }
    let all_slots_observed =
        !pairs.is_empty() && pairs.iter().all(|s| s.metrics.valid_observations > 0);
    pairs.sort_by(|a, b| {
        (b.metrics.valid_observations > 0)
            .cmp(&(a.metrics.valid_observations > 0))
            .then_with(|| b.best_edge_bp.total_cmp(&a.best_edge_bp))
    });
    PortfolioShadowReport {
        portfolio_id: portfolio_id.to_owned(),
        pair_count: pairs.len(),
        duration_secs,
        fx_source: fx_source.to_owned(),
        assume_fx_parity,
        total_valid_observations,
        readiness_eligible: !assume_fx_parity && all_slots_observed,
        total_signals_enter,
        total_imminent_funding_exits_emitted,
        total_imminent_funding_passive_preempts,
        total_cap_rotation_exits_emitted,
        total_fx_blocks,
        fx_block_reasons: total_fx_block_reasons,
        total_budget_blocks,
        budget_block_reasons: total_budget_block_reasons,
        total_shm_hits,
        total_rest_fallbacks,
        pairs,
    }
}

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
    pub cap_rotation: CapRotationConfig,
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
