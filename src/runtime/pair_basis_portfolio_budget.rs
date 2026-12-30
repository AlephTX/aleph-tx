//! Live & shadow portfolio entry-budget resolution, remaining-headroom downsizing,
//! effective per-slot IMR scaling, and intra-sweep virtual exposure overlays (Milestone 18).

use super::{PortfolioTelemetry, SiblingBudgetSnapshot};
use crate::daily_loss::DailyLossGuard;
use crate::runtime::pair_basis_portfolio::config::{
    PortfolioFlatRankingMode, PortfolioNotionalCapBasis,
};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    EntryGateDecision, PairBasisConfig, PairBasisCoordinator, effective_equity_after_reserve,
};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

/// Intra-sweep virtual exposure & margin overlay used by shadow sweeps after earlier flat slots
/// emit `ShadowSignal` entries so remaining unvisited flat slots re-rank against live headroom.
#[derive(Clone, Copy, Default)]
pub(in crate::runtime::pair_basis_portfolio) struct VirtualSweepOverlay<'a> {
    pub(in crate::runtime::pair_basis_portfolio) agg_one_side_usd: f64,
    pub(in crate::runtime::pair_basis_portfolio) venue_open:
        Option<&'a BTreeMap<&'static str, f64>>,
    pub(in crate::runtime::pair_basis_portfolio) venue_margin:
        Option<&'a BTreeMap<&'static str, f64>>,
}

/// Read-only live portfolio headroom and admission view passed into slot ranking so slots
/// blocked by remaining portfolio notional cap, per-venue margin/leverage caps, cooldowns,
/// retry backoffs, or unpriced-reserve daily-loss breaches never preempt executable peers.
#[derive(Clone, Copy)]
pub(in crate::runtime::pair_basis_portfolio) struct PortfolioRankingBudget<'a> {
    pub(in crate::runtime::pair_basis_portfolio) telemetry: &'a PortfolioTelemetry,
    pub(in crate::runtime::pair_basis_portfolio) daily_loss: &'a DailyLossGuard,
    pub(in crate::runtime::pair_basis_portfolio) caps: PortfolioRiskCaps,
    pub(in crate::runtime::pair_basis_portfolio) notional_cap_basis: PortfolioNotionalCapBasis,
    pub(in crate::runtime::pair_basis_portfolio) flat_ranking_mode: PortfolioFlatRankingMode,
    pub(in crate::runtime::pair_basis_portfolio) slot_retry_after_ms: &'a [u64],
    pub(in crate::runtime::pair_basis_portfolio) portfolio_unpriced_reserve_usd: f64,
    pub(in crate::runtime::pair_basis_portfolio) virtual_overlay: Option<VirtualSweepOverlay<'a>>,
}

pub(in crate::runtime::pair_basis_portfolio) fn validate_caps_and_policy(
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
) -> Result<()> {
    ensure!(
        caps.portfolio_max_notional_usd.is_finite() && caps.portfolio_max_notional_usd > 0.0,
        "portfolio_max_notional_usd must be finite and > 0"
    );
    ensure!(
        caps.max_venue_margin_util.is_finite()
            && caps.max_venue_margin_util > 0.0
            && caps.max_venue_margin_util <= 1.0,
        "max_venue_margin_util must be in (0, 1]"
    );
    ensure!(
        caps.max_venue_leverage.is_finite() && caps.max_venue_leverage > 0.0,
        "max_venue_leverage must be finite and > 0"
    );
    policy.flat_ranking_mode.validate()
}

/// Effective per-slot initial margin ratio from copied config fields (zero borrow across `gate`).
pub(in crate::runtime::pair_basis_portfolio) fn slot_effective_imr_raw(
    base_imr_fraction: Option<f64>,
    off_hours_imr_multiplier: Option<f64>,
    max_venue_leverage: f64,
    mode: PortfolioFlatRankingMode,
    now_ms: u64,
) -> f64 {
    let lev_imr = (1.0 / max_venue_leverage.max(1.0)).clamp(1e-4, 1.0);
    match mode {
        PortfolioFlatRankingMode::NetEdgeBps => lev_imr,
        PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier,
        } => {
            let base = base_imr_fraction
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0)
                .unwrap_or(lev_imr);
            let mult = if session_regime_at(now_ms) != SessionRegime::UsRth {
                let raw = off_hours_imr_multiplier.unwrap_or(default_off_hours_imr_multiplier);
                if raw.is_finite() { raw.max(1.0) } else { 1.0 }
            } else {
                1.0
            };
            (base * mult).max(1e-4)
        }
    }
}

/// Effective per-slot initial margin ratio aligned with `EdgePerQuotaAllocator`.
pub(in crate::runtime::pair_basis_portfolio) fn slot_effective_imr(
    cfg: &PairBasisConfig,
    max_venue_leverage: f64,
    mode: PortfolioFlatRankingMode,
    now_ms: u64,
) -> f64 {
    slot_effective_imr_raw(
        cfg.base_imr_fraction,
        cfg.off_hours_imr_multiplier,
        max_venue_leverage,
        mode,
        now_ms,
    )
}

impl PortfolioTelemetry {
    fn venue_leverage_headroom_checked(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        extra_margin_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
        margin_cap_imr: Option<(f64, f64)>,
    ) -> Option<f64> {
        let &(equity, avail) = self.venue_accounts.get(venue)?;
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
            || !extra_margin_usd.is_finite()
            || !venue_open_notional_usd.is_finite()
            || venue_open_notional_usd < 0.0
            || !max_venue_margin_util.is_finite()
            || !max_venue_leverage.is_finite()
            || max_venue_leverage <= 0.0
        {
            return None;
        }
        let intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            + extra_margin_usd.max(0.0);
        let eff_avail = (avail - intra).max(0.0);
        let used_margin = (equity - eff_avail).max(0.0);
        let util = used_margin / equity;
        if util >= max_venue_margin_util {
            return None;
        }
        let rem = if let Some((eff_imr, legs_on_venue)) = margin_cap_imr {
            if !eff_imr.is_finite()
                || eff_imr <= 0.0
                || !legs_on_venue.is_finite()
                || legs_on_venue <= 0.0
            {
                return None;
            }
            let rem_lev =
                (equity * max_venue_leverage - venue_open_notional_usd).max(0.0) / legs_on_venue;
            let rem_mgn =
                (equity * max_venue_margin_util - used_margin).max(0.0) / (legs_on_venue * eff_imr);
            rem_lev.min(rem_mgn)
        } else {
            (equity * max_venue_leverage - venue_open_notional_usd).max(0.0)
        };
        rem.is_finite().then_some(rem)
    }

    /// Resolve per-tick portfolio & per-venue entry budget with remaining-headroom clip downsizing.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn resolve_entry_budget_with_policy(
        &self,
        siblings: SiblingBudgetSnapshot,
        slot: crate::strategy::pair_basis::SlotValuation,
        ts: u64,
        clip_usd: f64,
        min_entry_usd: f64,
        venues: (&'static str, &'static str),
        extra_venue_margin_usd: (f64, f64),
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_eff_imr: Option<f64>,
    ) -> EntryGateDecision {
        let (window, total_open, p_open, h_open) = siblings.with_slot(slot);
        if ts == 0 || !window.is_some_and(|(lo, hi)| ts >= lo && ts <= hi) {
            return EntryGateDecision::Block("stale_open_position_valuation");
        }
        if !total_open.is_finite()
            || total_open < 0.0
            || !caps.portfolio_max_notional_usd.is_finite()
            || caps.portfolio_max_notional_usd <= 0.0
            || !clip_usd.is_finite()
            || clip_usd <= 0.0
            || !min_entry_usd.is_finite()
            || min_entry_usd < 0.0
        {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let scale = match policy.notional_cap_basis {
            PortfolioNotionalCapBasis::LegacyOneSide => 1.0,
            PortfolioNotionalCapBasis::TwoLegGross => 2.0,
        };
        let port_rem = (caps.portfolio_max_notional_usd / scale - total_open).max(0.0);
        if !port_rem.is_finite() || port_rem <= 1e-9 || port_rem + 1e-6 < min_entry_usd {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let margin_cap = match policy.flat_ranking_mode {
            PortfolioFlatRankingMode::NetEdgeBps => None,
            PortfolioFlatRankingMode::MarginEfficiency { .. } => {
                let eff_imr = slot_eff_imr
                    .unwrap_or_else(|| (1.0 / caps.max_venue_leverage.max(1.0)).clamp(1e-4, 1.0));
                let legs = if venues.0 == venues.1 { 2.0 } else { 1.0 };
                Some((eff_imr, legs))
            }
        };
        let Some(p_rem) = self.venue_leverage_headroom_checked(
            venues.0,
            p_open,
            extra_venue_margin_usd.0,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
        ) else {
            return EntryGateDecision::Block("portfolio_notional_cap");
        };
        let Some(h_rem) = self.venue_leverage_headroom_checked(
            venues.1,
            h_open,
            extra_venue_margin_usd.1,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
        ) else {
            return EntryGateDecision::Block("portfolio_notional_cap");
        };
        if p_rem <= 1e-9
            || p_rem + 1e-6 < min_entry_usd
            || h_rem <= 1e-9
            || h_rem + 1e-6 < min_entry_usd
        {
            return EntryGateDecision::Block("portfolio_notional_cap");
        }
        let eff_clip = clip_usd.min(port_rem).min(p_rem).min(h_rem);
        if eff_clip + 1e-6 >= clip_usd {
            EntryGateDecision::Allow
        } else {
            EntryGateDecision::AllowCapped(eff_clip)
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn resolve_entry_budget_with_extra_margin(
        &self,
        siblings: SiblingBudgetSnapshot,
        slot: crate::strategy::pair_basis::SlotValuation,
        ts: u64,
        clip_usd: f64,
        min_entry_usd: f64,
        venues: (&'static str, &'static str),
        extra_venue_margin_usd: (f64, f64),
        caps: PortfolioRiskCaps,
        notional_cap_basis: PortfolioNotionalCapBasis,
    ) -> EntryGateDecision {
        self.resolve_entry_budget_with_policy(
            siblings,
            slot,
            ts,
            clip_usd,
            min_entry_usd,
            venues,
            extra_venue_margin_usd,
            caps,
            PortfolioLoopPolicy {
                notional_cap_basis,
                flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            },
            None,
        )
    }

    #[cfg(test)]
    pub(in crate::runtime::pair_basis_portfolio) fn venue_allows_entry_with_extra_margin(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        clip_usd: f64,
        extra_margin_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
    ) -> bool {
        let Some(&(equity, avail)) = self.venue_accounts.get(venue) else {
            return false;
        };
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
            || !extra_margin_usd.is_finite()
        {
            return false;
        }
        let intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            + extra_margin_usd.max(0.0);
        let eff_avail = (avail - intra).max(0.0);
        let util = ((equity - eff_avail).max(0.0)) / equity;
        if util >= max_venue_margin_util {
            return false;
        }
        venue_open_notional_usd + clip_usd <= equity * max_venue_leverage + 1e-6
    }

    pub(in crate::runtime::pair_basis_portfolio) fn effective_equity_usd<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> f64 {
        let reserve: f64 = coords
            .iter()
            .map(PairBasisCoordinator::intra_window_unpriced_reserve_usd)
            .sum();
        effective_equity_after_reserve(self.total_equity_usd(), reserve)
    }

    pub(in crate::runtime::pair_basis_portfolio) fn ranking_budget_with_policy<
        'a,
        P: VenuePort,
        H: VenuePort,
    >(
        &'a self,
        coords: &[PairBasisCoordinator<P, H>],
        daily_loss: &'a DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &'a [u64],
        virtual_overlay: Option<VirtualSweepOverlay<'a>>,
    ) -> PortfolioRankingBudget<'a> {
        let portfolio_unpriced_reserve_usd = coords
            .iter()
            .map(PairBasisCoordinator::intra_window_unpriced_reserve_usd)
            .sum();
        PortfolioRankingBudget {
            telemetry: self,
            daily_loss,
            caps,
            notional_cap_basis: policy.notional_cap_basis,
            flat_ranking_mode: policy.flat_ranking_mode,
            slot_retry_after_ms,
            portfolio_unpriced_reserve_usd,
            virtual_overlay,
        }
    }

    #[cfg(test)]
    pub(in crate::runtime::pair_basis_portfolio) fn ranking_budget<
        'a,
        P: VenuePort,
        H: VenuePort,
    >(
        &'a self,
        coords: &[PairBasisCoordinator<P, H>],
        daily_loss: &'a DailyLossGuard,
        caps: PortfolioRiskCaps,
        notional_cap_basis: PortfolioNotionalCapBasis,
        slot_retry_after_ms: &'a [u64],
    ) -> PortfolioRankingBudget<'a> {
        self.ranking_budget_with_policy(
            coords,
            daily_loss,
            caps,
            PortfolioLoopPolicy {
                notional_cap_basis,
                flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            },
            slot_retry_after_ms,
            None,
        )
    }

    /// Clear a portfolio-managed slot's intra-window unpriced loss reserve ONLY once
    /// `PortfolioTelemetry` holds authoritative finite positive equity snapshots for BOTH
    /// venues at `observed_at_ms >= coord.last_unpriced_reserve_ms()`.
    pub(in crate::runtime::pair_basis_portfolio) fn maybe_clear_slot_unpriced_reserve<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coord: &mut PairBasisCoordinator<P, H>,
    ) {
        if coord.intra_window_unpriced_reserve_usd() == 0.0 {
            return;
        }
        let need_ms = coord.last_unpriced_reserve_ms();
        let cfg = coord.config();
        let fresh_obs = |venue: &'static str| {
            self.venue_account_observed_ms
                .get(venue)
                .copied()
                .filter(|&obs| obs > 0 && obs >= need_ms)
        };
        if let (Some(p_obs), Some(h_obs)) = (
            fresh_obs(cfg.primary.venue.as_str()),
            fresh_obs(cfg.hedge.venue.as_str()),
        ) {
            coord.clear_intra_window_unpriced_reserve(p_obs.max(h_obs));
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn clear_reconciled_unpriced_reserves<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &mut [PairBasisCoordinator<P, H>],
    ) {
        for coord in coords {
            self.maybe_clear_slot_unpriced_reserve(coord);
        }
    }
}
