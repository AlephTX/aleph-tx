//! Live & shadow portfolio entry-budget resolution, remaining-headroom downsizing,
//! effective per-slot IMR scaling, and intra-sweep virtual exposure overlays (Milestone 18).

use super::{PortfolioTelemetry, SiblingBudgetSnapshot};
use crate::daily_loss::DailyLossGuard;
use crate::runtime::pair_basis_portfolio::config::{
    PortfolioFlatRankingMode, PortfolioNotionalCapBasis,
};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::{LegRole, VenuePort};
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    EntryGateDecision, PairBasisConfig, PairBasisCoordinator, effective_equity_after_reserve,
};
use anyhow::{Result, ensure};
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;

/// O(1) sibling-visible state of one slot captured before stepping so intra-sweep tail
/// re-ranking also triggers when an open slot's `Hold` heals stale valuation or updates
/// `open_notional_usd` / pending / residual flags (`P2-1`), keeping unchanged flat `Hold`s O(1).
#[derive(Clone, Copy)]
pub(in crate::runtime::pair_basis_portfolio) struct SlotSiblingState {
    val_window: Option<(u64, u64)>,
    open_notional_usd: f64,
    intra_equity_deduction_usd: f64,
    pending_confirm: bool,
    confirmed_residual: bool,
}

impl SlotSiblingState {
    pub(in crate::runtime::pair_basis_portfolio) fn capture<P: VenuePort, H: VenuePort>(
        c: &PairBasisCoordinator<P, H>,
    ) -> Self {
        Self {
            val_window: c.open_valuation_valid_window(),
            open_notional_usd: c.open_notional_usd(),
            intra_equity_deduction_usd: c.total_intra_equity_deduction_usd(),
            pending_confirm: c.has_pending_position_confirmation(),
            confirmed_residual: c.confirmed_unplanned_residual_since_ms().is_some(),
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn changed_since(
        self,
        before: Self,
        now_ms: u64,
    ) -> bool {
        let fresh = |w: Option<(u64, u64)>| {
            w.is_some_and(|(lo, hi)| now_ms > 0 && now_ms >= lo && now_ms <= hi)
        };
        let ded_changed = self.intra_equity_deduction_usd.is_finite()
            != before.intra_equity_deduction_usd.is_finite()
            || (self.intra_equity_deduction_usd.is_finite()
                && (self.intra_equity_deduction_usd - before.intra_equity_deduction_usd).abs()
                    > 1e-6);
        fresh(self.val_window) != fresh(before.val_window)
            || (self.open_notional_usd - before.open_notional_usd).abs() > 1e-6
            || ded_changed
            || self.pending_confirm != before.pending_confirm
            || self.confirmed_residual != before.confirmed_residual
    }
}

pub(in crate::runtime::pair_basis_portfolio) fn observe_portfolio_funding_settlements<
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote>,
>(
    coords: &mut [PairBasisCoordinator<P, H>],
    now_ms: u64,
    fx_provider: &mut F,
) {
    for c in coords {
        c.observe_pre_step_funding_settlements(now_ms, fx_provider);
    }
}

pub(in crate::runtime::pair_basis_portfolio) fn uses_per_leg_venue_open(
    mode: PortfolioFlatRankingMode,
) -> bool {
    matches!(mode, PortfolioFlatRankingMode::MarginEfficiency { .. })
}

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
    pub(in crate::runtime::pair_basis_portfolio) funding_carry_ranking: FundingCarryRankingConfig,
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
    policy.flat_ranking_mode.validate()?;
    policy.funding_carry_ranking.validate()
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

/// Zero-borrow per-slot gate budget snapshot combining pre-step portfolio totals with live
/// intra-tick deduction deltas delivered via `SlotValuation::slot_deductions` (`P1-2`).
#[derive(Clone, Copy)]
pub(in crate::runtime::pair_basis_portfolio) struct ActiveSlotGateBudget {
    base_venue_ded: (f64, f64),
    total_equity_usd: f64,
    base_port_ded: f64,
    pre_slot_ded: (f64, f64, f64),
}

impl ActiveSlotGateBudget {
    fn combine(base: f64, pre: f64, cur: f64) -> f64 {
        if !base.is_finite() || !pre.is_finite() || !cur.is_finite() {
            f64::INFINITY
        } else {
            (base + (cur - pre)).max(0.0)
        }
    }

    pub(in crate::runtime::pair_basis_portfolio) fn live_venue_deductions(
        &self,
        slot_val: crate::strategy::pair_basis::SlotValuation,
    ) -> (f64, f64) {
        (
            Self::combine(
                self.base_venue_ded.0,
                self.pre_slot_ded.0,
                slot_val.slot_deductions.0,
            ),
            Self::combine(
                self.base_venue_ded.1,
                self.pre_slot_ded.1,
                slot_val.slot_deductions.1,
            ),
        )
    }

    pub(in crate::runtime::pair_basis_portfolio) fn live_effective_equity_usd(
        &self,
        slot_val: crate::strategy::pair_basis::SlotValuation,
    ) -> f64 {
        let port_ded = Self::combine(
            self.base_port_ded,
            self.pre_slot_ded.2,
            slot_val.slot_deductions.2,
        );
        effective_equity_after_reserve(self.total_equity_usd, port_ded)
    }
}

impl PortfolioTelemetry {
    /// Synchronize `coords[idx]` with this telemetry's authoritative venue observation watermarks
    /// and snapshot pre-step deductions so deferred intra-tick funding losses are visible inside
    /// `entry_gate` on the exact same tick (`P1-2`).
    pub(in crate::runtime::pair_basis_portfolio) fn capture_active_slot_gate_budget<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &mut [PairBasisCoordinator<P, H>],
        idx: usize,
        p_venue: &'static str,
        h_venue: &'static str,
    ) -> ActiveSlotGateBudget {
        let p_obs = self
            .venue_account_observed_ms
            .get(p_venue)
            .copied()
            .unwrap_or(0);
        let h_obs = self
            .venue_account_observed_ms
            .get(h_venue)
            .copied()
            .unwrap_or(0);
        coords[idx].set_portfolio_venue_obs_ms(p_obs, h_obs);
        let pre_slot_ded = coords[idx].slot_deduction_snapshot(p_obs, h_obs);
        ActiveSlotGateBudget {
            base_venue_ded: self.venue_equity_deductions_for_pair(coords, p_venue, h_venue),
            total_equity_usd: self.total_equity_usd(),
            base_port_ded: self.portfolio_equity_deduction_usd(coords),
            pre_slot_ded,
        }
    }

    /// Total un-reconciled intra-window realized losses and conservative unpriced reserves
    /// attributed across all portfolio slots to `venue` (active until `venue` delivers an
    /// authoritative account snapshot with `observed_at_ms >= last_*_ms`).
    pub(in crate::runtime::pair_basis_portfolio) fn venue_intra_equity_deduction_usd<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        venue: &'static str,
    ) -> f64 {
        let obs_ms = self
            .venue_account_observed_ms
            .get(venue)
            .copied()
            .unwrap_or(0);
        coords
            .iter()
            .map(|c| c.unreconciled_venue_equity_deduction_usd(venue, obs_ms))
            .sum()
    }

    pub(in crate::runtime::pair_basis_portfolio) fn venue_equity_deductions_for_pair<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        p_venue: &'static str,
        h_venue: &'static str,
    ) -> (f64, f64) {
        let p = self.venue_intra_equity_deduction_usd(coords, p_venue);
        let h = if h_venue == p_venue {
            p
        } else {
            self.venue_intra_equity_deduction_usd(coords, h_venue)
        };
        (p, h)
    }

    #[allow(clippy::too_many_arguments)]
    fn venue_leverage_headroom_checked(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        extra_margin_usd: f64,
        venue_equity_deduction_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
        margin_cap_imr: Option<(f64, f64)>,
    ) -> Option<f64> {
        let &(equity, avail) = self.venue_accounts.get(venue)?;
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
            || !extra_margin_usd.is_finite()
            || !venue_equity_deduction_usd.is_finite()
            || venue_equity_deduction_usd < 0.0
            || !venue_open_notional_usd.is_finite()
            || venue_open_notional_usd < 0.0
            || !max_venue_margin_util.is_finite()
            || !max_venue_leverage.is_finite()
            || max_venue_leverage <= 0.0
        {
            return None;
        }
        let eff_equity = (equity - venue_equity_deduction_usd).max(0.0);
        if eff_equity <= 0.0 {
            return None;
        }
        let intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            + extra_margin_usd.max(0.0);
        let eff_avail = (avail - venue_equity_deduction_usd - intra).max(0.0);
        let used_margin = (eff_equity - eff_avail).max(0.0);
        let util = used_margin / eff_equity;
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
            let rem_lev = (eff_equity * max_venue_leverage - venue_open_notional_usd).max(0.0)
                / legs_on_venue;
            let rem_mgn = (eff_equity * max_venue_margin_util - used_margin).max(0.0)
                / (legs_on_venue * eff_imr);
            rem_lev.min(rem_mgn)
        } else {
            (eff_equity * max_venue_leverage - venue_open_notional_usd).max(0.0)
        };
        rem.is_finite().then_some(rem)
    }

    /// Resolve per-tick portfolio & per-venue entry budget with remaining-headroom downsizing
    /// and zero intra-window per-venue loss/reserve deductions (legacy test compatibility).
    #[cfg(test)]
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
        self.resolve_entry_budget_with_policy_and_deductions(
            siblings,
            slot,
            ts,
            clip_usd,
            min_entry_usd,
            venues,
            extra_venue_margin_usd,
            (0.0, 0.0),
            caps,
            policy,
            slot_eff_imr,
        )
    }

    /// Resolve per-tick portfolio & per-venue entry budget with remaining-headroom clip
    /// downsizing and per-venue intra-window realized-loss / unpriced-reserve deductions.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn resolve_entry_budget_with_policy_and_deductions(
        &self,
        siblings: SiblingBudgetSnapshot,
        slot: crate::strategy::pair_basis::SlotValuation,
        ts: u64,
        clip_usd: f64,
        min_entry_usd: f64,
        venues: (&'static str, &'static str),
        extra_venue_margin_usd: (f64, f64),
        venue_equity_deductions_usd: (f64, f64),
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_eff_imr: Option<f64>,
    ) -> EntryGateDecision {
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let (window, total_open, p_open, h_open) =
            siblings.with_slot_mode(slot, per_leg && venues.0 == venues.1);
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
            venue_equity_deductions_usd.0,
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
            venue_equity_deductions_usd.1,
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
                ..PortfolioLoopPolicy::default()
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

    pub(in crate::runtime::pair_basis_portfolio) fn portfolio_equity_deduction_usd<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> f64 {
        coords
            .iter()
            .map(|c| {
                let cfg = c.config();
                let p_obs = self
                    .venue_account_observed_ms
                    .get(cfg.primary.venue.as_str())
                    .copied()
                    .unwrap_or(0);
                let h_obs = self
                    .venue_account_observed_ms
                    .get(cfg.hedge.venue.as_str())
                    .copied()
                    .unwrap_or(0);
                c.intra_window_unpriced_reserve_usd()
                    + c.unreconciled_slot_realized_loss_usd(p_obs, h_obs)
            })
            .sum()
    }

    #[cfg(test)]
    pub(in crate::runtime::pair_basis_portfolio) fn effective_equity_usd<
        P: VenuePort,
        H: VenuePort,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> f64 {
        effective_equity_after_reserve(
            self.total_equity_usd(),
            self.portfolio_equity_deduction_usd(coords),
        )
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
        let portfolio_unpriced_reserve_usd = self.portfolio_equity_deduction_usd(coords);
        PortfolioRankingBudget {
            telemetry: self,
            daily_loss,
            caps,
            notional_cap_basis: policy.notional_cap_basis,
            flat_ranking_mode: policy.flat_ranking_mode,
            funding_carry_ranking: policy.funding_carry_ranking,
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
                ..PortfolioLoopPolicy::default()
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
        let cfg = coord.config();
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if let Some(&p_obs) = self.venue_account_observed_ms.get(p_venue) {
            coord.clear_reconciled_leg_intra_state(LegRole::Primary, p_obs);
        }
        if let Some(&h_obs) = self.venue_account_observed_ms.get(h_venue) {
            coord.clear_reconciled_leg_intra_state(LegRole::Hedge, h_obs);
        }
        if coord.intra_window_unpriced_reserve_usd() == 0.0 {
            return;
        }
        let need_ms = coord.last_unpriced_reserve_ms();
        let fresh_obs = |venue: &'static str| {
            self.venue_account_observed_ms
                .get(venue)
                .copied()
                .filter(|&obs| obs > 0 && obs >= need_ms)
        };
        if let (Some(p_obs), Some(h_obs)) = (fresh_obs(p_venue), fresh_obs(h_venue)) {
            coord.clear_intra_window_unpriced_reserve(p_obs.max(h_obs));
        }
    }

    /// Record per-slot intra-window margin reservations on `"enter"` and clamp `"exit"`
    /// releases strictly to what `(pair_id, venue)` actually booked in the current reconcile
    /// window, preventing `UsRth -> OffHours` IMR hikes or pre-reconcile exits from erasing
    /// concurrent siblings' intra-window margin reservations (`P1-2`).
    pub(in crate::runtime::pair_basis_portfolio) fn record_paired_outcome_margin(
        &mut self,
        outcome: &crate::strategy::pair_basis::PairStepOutcome,
        fallback_clip_usd: f64,
        max_venue_leverage: f64,
        ranking_mode: PortfolioFlatRankingMode,
        cfg: &PairBasisConfig,
        now_ms: u64,
    ) {
        if let crate::strategy::pair_basis::PairStepOutcome::PairedExecuted {
            kind,
            first_leg,
            first_filled,
            second_filled,
            first_avg_px,
            second_avg_px,
            ..
        } = outcome
        {
            let eff_imr = slot_effective_imr(cfg, max_venue_leverage, ranking_mode, now_ms);
            let leg_margin =
                |qty: rust_decimal::Decimal, px: Option<rust_decimal::Decimal>| -> f64 {
                    let ntl = px
                        .and_then(|p| (qty.abs() * p).to_f64())
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(fallback_clip_usd);
                    ntl * eff_imr
                };
            let m1 = leg_margin(*first_filled, *first_avg_px);
            let m2 = leg_margin(*second_filled, *second_avg_px);
            let venues = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
            let (v1, v2) = match first_leg {
                crate::runtime::venue_port::LegRole::Primary => venues,
                crate::runtime::venue_port::LegRole::Hedge => (venues.1, venues.0),
            };
            if *kind == "enter" {
                for (v, m) in [(v1, m1), (v2, m2)] {
                    if m.is_finite() && m > 0.0 {
                        *self
                            .slot_intra_margin_consumed
                            .entry((cfg.pair_id.clone(), v))
                            .or_insert(0.0) += m;
                        self.record_intra_window_margin_entry(v, m);
                    }
                }
            } else if *kind == "exit" {
                for (v, m) in [(v1, m1), (v2, m2)] {
                    if m.is_finite()
                        && m > 0.0
                        && let Some(booked) = self
                            .slot_intra_margin_consumed
                            .get_mut(&(cfg.pair_id.clone(), v))
                    {
                        let rel = m.min(*booked).max(0.0);
                        *booked = (*booked - rel).max(0.0);
                        if rel > 0.0 {
                            self.release_intra_window_margin_exit(v, rel);
                        }
                    }
                }
            }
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

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn maybe_rerank_live_tail<
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote>,
    >(
        &self,
        pass: &super::SlotPass,
        tail: &mut [usize],
        coords: &[PairBasisCoordinator<P, H>],
        idx: usize,
        before_sib: SlotSiblingState,
        should_rerank: bool,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        now_ms: u64,
        fx_provider: &mut F,
    ) {
        if tail.is_empty() {
            return;
        }
        if should_rerank
            || SlotSiblingState::capture(&coords[idx]).changed_since(before_sib, now_ms)
        {
            let nb = self.ranking_budget_with_policy(
                coords,
                daily_loss,
                caps,
                policy,
                slot_retry_after_ms,
                None,
            );
            pass.rerank_tail_with_budget(tail, coords, now_ms, fx_provider, Some(nb));
        }
    }
}
