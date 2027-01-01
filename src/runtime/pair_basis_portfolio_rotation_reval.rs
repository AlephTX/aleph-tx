//! Live & shadow challenger actionability and mid-sweep second-leg revalidation helpers
//! factored out of `pair_basis_portfolio_rotation_state.rs` (`Milestone 24 R2 + 26 R2 P1-1/P1-2`).

use super::super::budget::{slot_effective_imr, uses_per_leg_venue_open};
use super::super::ranking::estimate_fast_net_entry_edge_bp_with_policy;
use super::super::{PortfolioTelemetry, SiblingBudgetSnapshot, VirtualSweepOverlay};
use super::{ChallengerMeta, IncumbentReleaseRef, PortfolioRotationState};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::config::{
    PortfolioFlatRankingMode, PortfolioNotionalCapBasis,
};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_rotation::RotationDecision;
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, effective_equity_after_reserve,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

impl PortfolioTelemetry {
    pub(in crate::runtime::pair_basis_portfolio) fn slot_booked_intra_margin(
        &self,
        pair_id: &str,
        venue: &'static str,
    ) -> f64 {
        self.slot_intra_margin_consumed
            .get(&(pair_id.to_owned(), venue))
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
    }

    #[allow(clippy::too_many_arguments)]
    fn venue_headroom_with_released_margin(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        released_margin_usd: f64,
        venue_equity_deduction_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
        margin_cap_imr: Option<(f64, f64)>,
        allow_zero_on_margin_saturated: bool,
    ) -> Option<f64> {
        let &(equity, avail) = self.venue_accounts.get(venue)?;
        if !equity.is_finite()
            || equity <= 0.0
            || !avail.is_finite()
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
        let cur_intra = self
            .venue_intra_margin_consumed
            .get(venue)
            .copied()
            .unwrap_or(0.0)
            .max(0.0);
        let eff_intra = (cur_intra - released_margin_usd).max(0.0);
        let eff_avail = (avail - venue_equity_deduction_usd - eff_intra).max(0.0);
        let used_margin = (eff_equity - eff_avail).max(0.0);
        let util = used_margin / eff_equity;
        if util >= max_venue_margin_util {
            return allow_zero_on_margin_saturated.then_some(0.0);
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

    /// Continuous post-release one-side headroom (`USD >= 0.0`) without enforcing `min_entry_usd`,
    /// returning `None` only when valuation/venue telemetry is missing, stale, or invalid.
    pub(super) fn raw_unlocked_cap_for_releases(
        &self,
        releases: &[(IncumbentReleaseRef<'_>, f64)],
        chal: &ChallengerMeta,
        now_ms: u64,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
    ) -> Option<f64> {
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut adj_sib = chal.siblings;
        let mut rel_margin_p = 0.0_f64;
        let mut rel_margin_h = 0.0_f64;
        for &(inc, release_frac) in releases {
            let f = release_frac.clamp(0.0, 1.0);
            let rel_ntl = inc.open_notional_usd * f;
            adj_sib.agg_notional = (adj_sib.agg_notional - rel_ntl).max(0.0);
            if per_leg {
                if inc.p_venue == chal.p_venue {
                    adj_sib.primary_venue_open = (adj_sib.primary_venue_open - rel_ntl).max(0.0);
                }
                if inc.h_venue == chal.p_venue {
                    adj_sib.primary_venue_open = (adj_sib.primary_venue_open - rel_ntl).max(0.0);
                }
                if inc.p_venue == chal.h_venue {
                    adj_sib.hedge_venue_open = (adj_sib.hedge_venue_open - rel_ntl).max(0.0);
                }
                if inc.h_venue == chal.h_venue {
                    adj_sib.hedge_venue_open = (adj_sib.hedge_venue_open - rel_ntl).max(0.0);
                }
            } else {
                if inc.p_venue == chal.p_venue || inc.h_venue == chal.p_venue {
                    adj_sib.primary_venue_open = (adj_sib.primary_venue_open - rel_ntl).max(0.0);
                }
                if inc.p_venue == chal.h_venue || inc.h_venue == chal.h_venue {
                    adj_sib.hedge_venue_open = (adj_sib.hedge_venue_open - rel_ntl).max(0.0);
                }
            }
            if f >= 1.0 - 1e-9 {
                adj_sib.open_pairs = adj_sib.open_pairs.saturating_sub(1);
                if inc.p_venue == chal.p_venue || inc.h_venue == chal.p_venue {
                    adj_sib.primary_venue_open_slots =
                        adj_sib.primary_venue_open_slots.saturating_sub(1);
                }
                if inc.p_venue == chal.h_venue || inc.h_venue == chal.h_venue {
                    adj_sib.hedge_venue_open_slots =
                        adj_sib.hedge_venue_open_slots.saturating_sub(1);
                }
            }
            rel_margin_p += self.slot_booked_intra_margin(inc.pair_id, chal.p_venue) * f;
            rel_margin_h += self.slot_booked_intra_margin(inc.pair_id, chal.h_venue) * f;
        }
        let (window, total_open, p_open, h_open) =
            adj_sib.with_slot_mode(chal.slot_val, per_leg && chal.p_venue == chal.h_venue);
        if now_ms == 0 || !window.is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi) {
            return None;
        }
        if policy
            .slot_caps
            .entry_block_reason(
                adj_sib.open_pairs,
                (chal.p_venue, adj_sib.primary_venue_open_slots),
                (chal.h_venue, adj_sib.hedge_venue_open_slots),
            )
            .is_some()
        {
            return Some(0.0);
        }
        let scale = match policy.notional_cap_basis {
            PortfolioNotionalCapBasis::LegacyOneSide => 1.0,
            PortfolioNotionalCapBasis::TwoLegGross => 2.0,
        };
        let port_rem = (caps.portfolio_max_notional_usd / scale - total_open).max(0.0);
        if !port_rem.is_finite() {
            return None;
        }
        let margin_cap = match policy.flat_ranking_mode {
            PortfolioFlatRankingMode::NetEdgeBps => None,
            PortfolioFlatRankingMode::MarginEfficiency { .. } => {
                let legs = if chal.p_venue == chal.h_venue {
                    2.0
                } else {
                    1.0
                };
                Some((chal.eff_imr, legs))
            }
        };
        let rel_p = rel_margin_p - chal.extra_margin.0;
        let rel_h = rel_margin_h - chal.extra_margin.1;
        let p_rem = self.venue_headroom_with_released_margin(
            chal.p_venue,
            p_open,
            rel_p,
            chal.venue_deductions.0,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
            true,
        )?;
        let h_rem = self.venue_headroom_with_released_margin(
            chal.h_venue,
            h_open,
            rel_h,
            chal.venue_deductions.1,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
            true,
        )?;
        let cap = chal.clip_usd.min(port_rem).min(p_rem).min(h_rem);
        cap.is_finite().then_some(cap.max(0.0))
    }

    pub(super) fn unlocked_cap_for_releases(
        &self,
        releases: &[(IncumbentReleaseRef<'_>, f64)],
        chal: &ChallengerMeta,
        now_ms: u64,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
    ) -> Option<f64> {
        let cap = self.raw_unlocked_cap_for_releases(releases, chal, now_ms, caps, policy)?;
        (cap > 1e-9 && cap + 1e-6 >= chal.min_entry_usd).then_some(cap)
    }
}

impl PortfolioRotationState {
    #[allow(clippy::too_many_arguments)]
    fn capture_live_challenger_gate<P: VenuePort, H: VenuePort>(
        &self,
        chal_idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
    ) -> Option<(ChallengerMeta, EntryGateDecision)> {
        let coord = coords.get(chal_idx)?;
        if coord.has_open_position()
            || coord.is_halted()
            || coord.entry_cooldown_active(now_ms)
            || self.is_reentry_blocked(chal_idx, now_ms)
            || slot_retry_after_ms.get(chal_idx).copied().unwrap_or(0) > now_ms
            || coord
                .incomplete_cash_or_reserve_entry_block(now_ms, None)
                .is_some()
        {
            return None;
        }
        let eff_eq = effective_equity_after_reserve(
            telemetry.total_equity_usd(),
            telemetry.portfolio_equity_deduction_usd(coords),
        );
        if daily_loss.would_breach(eff_eq, utc_day_from_ms(now_ms)) {
            return None;
        }
        let cfg = coord.config();
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if telemetry.venue_in_cooldown(p_venue, now_ms)
            || telemetry.venue_in_cooldown(h_venue, now_ms)
        {
            return None;
        }
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut siblings =
            SiblingBudgetSnapshot::capture_with_mode(coords, chal_idx, p_venue, h_venue, per_leg);
        let extra_margin = virtual_overlay.map_or((0.0, 0.0), |ov| {
            siblings.apply_virtual_overlay(ov, p_venue, h_venue)
        });
        let min_entry_usd = cfg
            .primary
            .min_order_notional_usd
            .max(cfg.hedge.min_order_notional_usd);
        let eff_imr = slot_effective_imr(
            cfg,
            caps.max_venue_leverage,
            policy.flat_ranking_mode,
            now_ms,
        );
        let venue_deductions = telemetry.venue_equity_deductions_for_pair(coords, p_venue, h_venue);
        let slot_val = coord.slot_valuation();
        let dec = telemetry.resolve_entry_budget_with_policy_and_deductions(
            siblings,
            slot_val,
            now_ms,
            cfg.clip_usd,
            min_entry_usd,
            (p_venue, h_venue),
            extra_margin,
            venue_deductions,
            caps,
            policy,
            Some(eff_imr),
        );
        Some((
            ChallengerMeta {
                slot_idx: chal_idx,
                p_venue,
                h_venue,
                clip_usd: cfg.clip_usd,
                min_entry_usd,
                requested_usd: cfg.clip_usd,
                min_exec_usd: min_entry_usd,
                full_net_edge_bp: 0.0,
                eff_imr,
                siblings,
                slot_val,
                extra_margin,
                venue_deductions,
            },
            dec,
        ))
    }

    /// Verify that a previously preempted challenger is still flat, uncooled, budget-admissible,
    /// and actionable right after an incumbent's resting passive exit settled with a maker fill
    /// (`Round 8 P1-2`). Prevents vanished challengers from arming `cooldown_ms` or priority.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn is_challenger_actionable_now<P, H, F>(
        &self,
        chal_idx: usize,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> bool
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let Some((meta, dec)) = self.capture_live_challenger_gate(
            chal_idx,
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay,
            now_ms,
        ) else {
            return false;
        };
        let cap_opt = match dec {
            EntryGateDecision::Allow => Some(meta.clip_usd),
            EntryGateDecision::AllowCapped(c) => Some(c),
            EntryGateDecision::Block(_) => return false,
        };
        let Some(score) = estimate_fast_net_entry_edge_bp_with_policy(
            &coords[chal_idx],
            now_ms,
            fx_provider,
            cap_opt.map(|c| c + 1e-6),
            policy.funding_carry_ranking,
        ) else {
            return false;
        };
        score.actionable && score.net_edge_bp.is_finite() && score.net_edge_bp > 0.0
    }

    /// Re-verify before firing leg 2 of a two-incumbent split-release rotation (`M26A + R1/R3`)
    /// that the promoted challenger is still flat, uncooled, actionable, under-funded relative to
    /// its full unscoped clip (accounting for any pending passive Leg-1 release), strictly gains
    /// admissible headroom from Leg 2 across portfolio and per-venue leverage/margin caps, and
    /// still clears the shared [`PairReleaseHurdle`] — returning the tightened `target_exit_bp`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn is_second_leg_still_needed<P, H, F>(
        &self,
        leg_b: RotationDecision,
        plan: &crate::strategy::basis_rotation::RotationPlan,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> Option<f64>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let h = plan.release_hurdle?;
        let (inc_idx, chal_idx) = (leg_b.incumbent_slot_idx, leg_b.challenger_slot_idx);
        let inc_coord = coords.get(inc_idx)?;
        if !inc_coord.has_open_position()
            || inc_coord.is_halted()
            || inc_coord.has_active_passive_exit()
        {
            return None;
        }
        let (meta_chal, dec) = self.capture_live_challenger_gate(
            chal_idx,
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay,
            now_ms,
        )?;
        if matches!(
            dec,
            EntryGateDecision::Allow | EntryGateDecision::Block("stale_open_position_valuation")
        ) {
            return None;
        }
        let full_score = estimate_fast_net_entry_edge_bp_with_policy(
            &coords[chal_idx],
            now_ms,
            fx_provider,
            None,
            policy.funding_carry_ranking,
        )?;
        if !full_score.actionable
            || !full_score.net_edge_bp.is_finite()
            || full_score.net_edge_bp <= 0.0
            || !full_score.executable_notional_usd.is_finite()
            || full_score.executable_notional_usd <= 0.0
        {
            return None;
        }
        let min_exec_usd = full_score
            .min_executable_notional_usd
            .max(meta_chal.min_entry_usd);
        let min_req_usd = min_exec_usd;

        // Include any resting passive Leg-1 release for this challenger when computing continuous
        // pre-Leg-2 headroom so zero-gain Leg 2 is rejected and passive Leg 1 is never ignored.
        let mut releases: Vec<(IncumbentReleaseRef<'_>, f64)> =
            self.prior_pending_passive_releases_for(chal_idx, coords);
        let cur_rem =
            telemetry.raw_unlocked_cap_for_releases(&releases, &meta_chal, now_ms, caps, policy)?;
        if cur_rem + 1e-6 >= full_score.executable_notional_usd {
            return None;
        }

        let inc_open = inc_coord.open_notional_usd();
        if !inc_open.is_finite() || inc_open <= 0.0 {
            return None;
        }
        let rel_frac = match leg_b.max_close_qty {
            Some(q) => {
                let inv_abs = inc_coord
                    .core()
                    .inv_primary()
                    .abs()
                    .min(inc_coord.core().inv_hedge().abs());
                if inv_abs <= Decimal::ZERO {
                    return None;
                }
                (q / inv_abs).to_f64().unwrap_or(1.0).clamp(0.0, 1.0)
            }
            None => 1.0,
        };
        let inc_cfg = inc_coord.config();
        releases.push((
            IncumbentReleaseRef {
                pair_id: &inc_cfg.pair_id,
                p_venue: inc_cfg.primary.venue.as_str(),
                h_venue: inc_cfg.hedge.venue.as_str(),
                open_notional_usd: inc_open,
            },
            rel_frac,
        ));
        let post_cap =
            telemetry.unlocked_cap_for_releases(&releases, &meta_chal, now_ms, caps, policy)?;
        if post_cap <= cur_rem + 1e-6 || post_cap + 1e-6 < min_req_usd {
            return None;
        }
        let score = estimate_fast_net_entry_edge_bp_with_policy(
            &coords[chal_idx],
            now_ms,
            fx_provider,
            Some(post_cap + 1e-6),
            policy.funding_carry_ranking,
        )?;
        if !(score.actionable
            && score.net_edge_bp.is_finite()
            && score.net_edge_bp > 0.0
            && score.executable_notional_usd > cur_rem + 1e-6
            && score.executable_notional_usd + 1e-6 >= min_req_usd)
        {
            return None;
        }
        h.tighten_second_leg_target(
            leg_b,
            plan.first_sacrifice_bps,
            score.executable_notional_usd.min(post_cap),
            score.net_edge_bp,
        )
    }
}
