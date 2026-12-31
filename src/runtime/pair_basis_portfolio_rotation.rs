//! Live & shadow saturated-cap open-position opportunity-cost rotation controller
//! (`Milestone 22A`) plus shared portfolio sleep/passive-wake utilities.

#[path = "pair_basis_portfolio_rotation_reval.rs"]
mod reval;
#[path = "pair_basis_portfolio_rotation_state.rs"]
mod state;
pub(in crate::runtime::pair_basis_portfolio) use state::PortfolioRotationState;

pub(in crate::runtime::pair_basis_portfolio) use super::super::types::{
    apply_shadow_virtual_exit_release, next_passive_wake_at, promote_challenger_after_open_slots,
    sleep_interruptible,
};
use super::budget::{slot_effective_imr, uses_per_leg_venue_open};
use super::ranking::{book_l2_order_valid, estimate_fast_net_entry_edge_bp_with_policy};
use super::{PortfolioTelemetry, SiblingBudgetSnapshot, VirtualSweepOverlay};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::{NormalizedLegBook, quantize_shared_step_qty};
use crate::strategy::basis_funding_ranking::{
    evaluate_imminent_adverse_funding_exit, funding_carry_adjustment_bps,
};
#[cfg(test)]
use crate::strategy::basis_rotation::RotationDecision;
use crate::strategy::basis_rotation::{
    RotationChallengerCandidate, RotationIncumbentCandidate, RotationPlan,
    UnlockedChallengerAllocation, build_incumbent_partial_spec, evaluate_incumbent_close_edges,
    evaluate_incumbent_l1_close_edge, select_cap_rotation_plan,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, effective_equity_after_reserve,
    scale_book_prices_sided,
};
use rust_decimal::Decimal;

#[derive(Clone, Copy)]
pub(super) struct IncumbentReleaseRef<'a> {
    pub(super) pair_id: &'a str,
    pub(super) p_venue: &'static str,
    pub(super) h_venue: &'static str,
    pub(super) open_notional_usd: f64,
}

pub(super) struct IncumbentMeta {
    pub(super) slot_idx: usize,
    pub(super) pair_id: String,
    pub(super) p_venue: &'static str,
    pub(super) h_venue: &'static str,
    pub(super) open_notional_usd: f64,
    pub(super) eval_p: NormalizedLegBook,
    pub(super) h_book: NormalizedLegBook,
    pub(super) pos_sign: i8,
    pub(super) slippage_bps: f64,
    pub(super) resting_passive: bool,
}

impl IncumbentMeta {
    pub(super) fn as_release_ref(&self) -> IncumbentReleaseRef<'_> {
        IncumbentReleaseRef {
            pair_id: &self.pair_id,
            p_venue: self.p_venue,
            h_venue: self.h_venue,
            open_notional_usd: self.open_notional_usd,
        }
    }
}

pub(super) struct ChallengerMeta {
    pub(super) slot_idx: usize,
    pub(super) p_venue: &'static str,
    pub(super) h_venue: &'static str,
    pub(super) clip_usd: f64,
    pub(super) min_entry_usd: f64,
    pub(super) requested_usd: f64,
    pub(super) min_exec_usd: f64,
    pub(super) full_net_edge_bp: f64,
    pub(super) eff_imr: f64,
    pub(super) siblings: SiblingBudgetSnapshot,
    pub(super) slot_val: crate::strategy::pair_basis::SlotValuation,
    pub(super) extra_margin: (f64, f64),
    pub(super) venue_deductions: (f64, f64),
}

impl PortfolioRotationState {
    /// Evaluate whether one (or up to two when `max_incumbents_per_rotation >= 2`) open balanced
    /// incumbent should proactively rotate out on this tick to unlock a currently cap-blocked
    /// actionable flat challenger.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn plan_tick_plan<P, H, F>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        now_ms: u64,
        fx_provider: &mut F,
    ) -> Option<RotationPlan>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        self.plan_tick_plan_with_overlay(
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            None,
            now_ms,
            fx_provider,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn plan_tick<P, H, F>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        now_ms: u64,
        fx_provider: &mut F,
    ) -> Option<RotationDecision>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        self.plan_tick_plan(
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            now_ms,
            fx_provider,
        )
        .and_then(RotationPlan::into_single)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn plan_tick_plan_with_overlay<P, H, F>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> Option<RotationPlan>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        self.plan_tick_plan_with_overlay_and_allowed(
            coords,
            telemetry,
            daily_loss,
            caps,
            policy,
            slot_retry_after_ms,
            virtual_overlay,
            None,
            now_ms,
            fx_provider,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn plan_tick_plan_with_overlay_and_allowed<
        P,
        H,
        F,
    >(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        telemetry: &PortfolioTelemetry,
        daily_loss: &DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        virtual_overlay: Option<VirtualSweepOverlay<'_>>,
        allowed_incumbents: Option<&[usize]>,
        now_ms: u64,
        fx_provider: &mut F,
    ) -> Option<RotationPlan>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let rot_cfg = policy.cap_rotation;
        if !rot_cfg.enabled || coords.len() < 2 {
            return None;
        }
        if !self.pending_passive_rotations.is_empty() {
            return None;
        }
        if let Some(prev) = self.last_rotation_ms
            && now_ms < prev.saturating_add(rot_cfg.cooldown_ms)
        {
            return None;
        }
        if let Some((inc, _)) = self.pending_passive_preempt
            && coords
                .get(inc)
                .is_some_and(PairBasisCoordinator::has_active_passive_exit)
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
        if coords.iter().any(|c| {
            c.has_pending_position_confirmation()
                || c.confirmed_unplanned_residual_since_ms().is_some()
        }) {
            return None;
        }

        let mut incumbents = Vec::new();
        let mut inc_meta = Vec::new();
        for (idx, coord) in coords.iter().enumerate() {
            if allowed_incumbents.is_some_and(|allowed| !allowed.contains(&idx)) {
                continue;
            }
            let resting_passive = coord.has_active_passive_exit();
            if !coord.has_open_position()
                || coord.is_halted()
                || (resting_passive
                    && !(rot_cfg.preempt_resting_passive_exit
                        && coord.has_resting_passive_exit_for_rotation()))
                || (!resting_passive && coord.core().in_flight())
                || slot_retry_after_ms.get(idx).copied().unwrap_or(0) > now_ms
            {
                continue;
            }
            let cfg = coord.config();
            let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
            if telemetry.venue_in_cooldown(p_venue, now_ms)
                || telemetry.venue_in_cooldown(h_venue, now_ms)
            {
                continue;
            }
            let inv_p = coord.core().inv_primary();
            let inv_h = coord.core().inv_hedge();
            let dust = cfg.primary.step_size.min(cfg.hedge.step_size) * Decimal::new(5, 1);
            if inv_p.abs() <= dust || (inv_p + inv_h).abs() > dust {
                continue;
            }
            let Some(open_ms) = coord.core().entry_open_ms() else {
                continue;
            };
            if now_ms < open_ms || now_ms - open_ms < rot_cfg.min_hold_dwell_ms {
                continue;
            }
            let open_notional_usd = coord.open_notional_usd();
            if !open_notional_usd.is_finite()
                || open_notional_usd <= 0.0
                || !coord
                    .open_valuation_valid_window()
                    .is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi)
            {
                continue;
            }
            if !(coord.primary_port().has_fast_book_feed()
                && coord.hedge_port().has_fast_book_feed())
            {
                continue;
            }
            let Some(p_book) = coord.primary_port().try_read_fast_book(now_ms) else {
                continue;
            };
            let Some(h_book) = coord.hedge_port().try_read_fast_book(now_ms) else {
                continue;
            };
            let core_cfg = coord.core().config();
            if core_cfg.book_problem(now_ms, &p_book, &h_book).is_some()
                || !book_l2_order_valid(&p_book)
                || !book_l2_order_valid(&h_book)
                || !coord
                    .core()
                    .entry_refresh_ready(p_book.receipt_ms, h_book.receipt_ms)
            {
                continue;
            }
            let audit = coord.audit();
            let eval_p = if audit.requires_cross_stablecoin_peg {
                let fx = fx_provider(&audit.primary_settlement, &audit.hedge_settlement, now_ms);
                let Ok(resolved) = cfg.resolve_fx(true, fx, now_ms) else {
                    continue;
                };
                if resolved.parity_fallback {
                    continue;
                }
                let Ok(scaled) = scale_book_prices_sided(&p_book, resolved.scales) else {
                    continue;
                };
                if core_cfg.book_problem(now_ms, &scaled, &h_book).is_some() {
                    continue;
                }
                scaled
            } else {
                p_book
            };
            let Ok(close_qty) = quantize_shared_step_qty(
                inv_p.abs().min(inv_h.abs()),
                cfg.primary.step_size,
                cfg.hedge.step_size,
            ) else {
                continue;
            };
            if close_qty <= dust {
                continue;
            }
            let pos_sign: i8 = if inv_p > Decimal::ZERO { 1 } else { -1 };
            let Some(close_l1_edge_bp) =
                evaluate_incumbent_l1_close_edge(&eval_p, &h_book, pos_sign)
            else {
                continue;
            };
            let close_l2_vwap_edge_bp = evaluate_incumbent_close_edges(
                &eval_p,
                &h_book,
                pos_sign,
                close_qty,
                cfg.slippage_bps,
            )
            .map(|(_, l2)| l2);
            if !rot_cfg.allow_partial_tranche && close_l2_vwap_edge_bp.is_none() {
                continue;
            }
            let funding_clock = if cfg.market_meta.funding_settlement.enabled
                || policy.funding_carry_ranking.enabled
            {
                coord.venue_funding_sample(now_ms)
            } else {
                None
            };
            let eff_band_exit_bp = coord.effective_exit_bp(now_ms);
            let funding_exit_adj_bp =
                crate::strategy::pair_basis::market_meta::funding_exit_adjustment_bps(
                    &cfg.market_meta.funding_settlement,
                    funding_clock,
                    pos_sign,
                );
            let eff_voluntary_exit_bp = evaluate_imminent_adverse_funding_exit(
                &cfg.market_meta.funding_settlement,
                funding_clock,
                now_ms,
                pos_sign,
                eff_band_exit_bp,
                eff_band_exit_bp + funding_exit_adj_bp,
            )
            .eff_exit_bp;
            let incumbent_carry_bps = if policy.funding_carry_ranking.enabled {
                funding_carry_adjustment_bps(
                    &policy.funding_carry_ranking,
                    funding_clock,
                    now_ms,
                    pos_sign > 0,
                    24.0,
                )
            } else {
                0.0
            };
            let partial = rot_cfg
                .allow_partial_tranche
                .then(|| {
                    let leg_constraints =
                        crate::runtime::venue_port::pair_leg_constraints(&cfg.primary, &cfg.hedge)
                            .ok()?;
                    build_incumbent_partial_spec(
                        &leg_constraints,
                        close_qty,
                        dust,
                        &eval_p,
                        &h_book,
                        pos_sign,
                    )
                })
                .flatten();
            incumbents.push(RotationIncumbentCandidate {
                slot_idx: idx,
                open_notional_usd,
                hold_ms: now_ms - open_ms,
                eff_voluntary_exit_bp,
                close_l1_edge_bp,
                close_l2_vwap_edge_bp,
                incumbent_carry_bps,
                partial,
            });
            inc_meta.push(IncumbentMeta {
                slot_idx: idx,
                pair_id: cfg.pair_id.clone(),
                p_venue,
                h_venue,
                open_notional_usd,
                eval_p,
                h_book,
                pos_sign,
                slippage_bps: cfg.slippage_bps,
                resting_passive,
            });
        }
        if incumbents.is_empty() {
            return None;
        }

        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut challengers = Vec::new();
        let mut chal_meta = Vec::new();
        for (idx, coord) in coords.iter().enumerate() {
            if coord.has_open_position()
                || coord.is_halted()
                || coord.entry_cooldown_active(now_ms)
                || self.is_reentry_blocked(idx, now_ms)
                || slot_retry_after_ms.get(idx).copied().unwrap_or(0) > now_ms
                || coord
                    .incomplete_cash_or_reserve_entry_block(now_ms, None)
                    .is_some()
            {
                continue;
            }
            let cfg = coord.config();
            let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
            if telemetry.venue_in_cooldown(p_venue, now_ms)
                || telemetry.venue_in_cooldown(h_venue, now_ms)
            {
                continue;
            }
            let mut siblings =
                SiblingBudgetSnapshot::capture_with_mode(coords, idx, p_venue, h_venue, per_leg);
            let mut extra_margin = (0.0_f64, 0.0_f64);
            if let Some(ov) = virtual_overlay {
                siblings.agg_notional = (siblings.agg_notional + ov.agg_one_side_usd).max(0.0);
                if let Some(vo) = ov.venue_open {
                    siblings.primary_venue_open = (siblings.primary_venue_open
                        + vo.get(p_venue).copied().unwrap_or(0.0))
                    .max(0.0);
                    siblings.hedge_venue_open = (siblings.hedge_venue_open
                        + vo.get(h_venue).copied().unwrap_or(0.0))
                    .max(0.0);
                }
                if let Some(vm) = ov.venue_margin {
                    extra_margin = (
                        vm.get(p_venue).copied().unwrap_or(0.0),
                        vm.get(h_venue).copied().unwrap_or(0.0),
                    );
                }
            }
            let slot_val = coord.slot_valuation();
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
            let venue_deductions =
                telemetry.venue_equity_deductions_for_pair(coords, p_venue, h_venue);
            let cur_dec = telemetry.resolve_entry_budget_with_policy_and_deductions(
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
            // Rotation ONLY triggers for challengers strictly blocked by portfolio/venue caps.
            if !matches!(cur_dec, EntryGateDecision::Block("portfolio_notional_cap")) {
                continue;
            }
            let mut meta = ChallengerMeta {
                slot_idx: idx,
                p_venue,
                h_venue,
                clip_usd: cfg.clip_usd,
                min_entry_usd,
                requested_usd: 0.0,
                min_exec_usd: min_entry_usd,
                full_net_edge_bp: 0.0,
                eff_imr,
                siblings,
                slot_val,
                extra_margin,
                venue_deductions,
            };
            let mut max_unlocked = inc_meta
                .iter()
                .filter_map(|inc| {
                    telemetry.unlocked_cap_for_releases(
                        &[(inc.as_release_ref(), 1.0)],
                        &meta,
                        now_ms,
                        caps,
                        policy,
                    )
                })
                .fold(0.0_f64, f64::max);
            if rot_cfg.max_incumbents_per_rotation >= 2 {
                for i in 0..inc_meta.len() {
                    if inc_meta[i].resting_passive {
                        continue;
                    }
                    for j in (i + 1)..inc_meta.len() {
                        if inc_meta[j].resting_passive {
                            continue;
                        }
                        if let Some(u) = telemetry.unlocked_cap_for_releases(
                            &[
                                (inc_meta[i].as_release_ref(), 1.0),
                                (inc_meta[j].as_release_ref(), 1.0),
                            ],
                            &meta,
                            now_ms,
                            caps,
                            policy,
                        ) {
                            max_unlocked = max_unlocked.max(u);
                        }
                    }
                }
            }
            if max_unlocked <= 0.0 {
                continue;
            }
            let Some(score) = estimate_fast_net_entry_edge_bp_with_policy(
                coord,
                now_ms,
                fx_provider,
                Some(max_unlocked + 1e-6),
                policy.funding_carry_ranking,
            ) else {
                continue;
            };
            if !score.actionable || !score.net_edge_bp.is_finite() || score.net_edge_bp <= 0.0 {
                continue;
            }
            let min_exec_usd = score.min_executable_notional_usd.max(min_entry_usd);
            meta.requested_usd = score.executable_notional_usd;
            meta.min_exec_usd = min_exec_usd;
            meta.full_net_edge_bp = score.net_edge_bp;
            challengers.push(RotationChallengerCandidate {
                slot_idx: idx,
                net_edge_bp: score.net_edge_bp,
                expected_exit_bp_floor: cfg.exit_bp.min(0.0),
                requested_notional_usd: score.executable_notional_usd,
                min_executable_notional_usd: min_exec_usd,
            });
            chal_meta.push(meta);
        }
        if challengers.is_empty() {
            return None;
        }

        let inc_pair_eligible: Vec<bool> = inc_meta.iter().map(|m| !m.resting_passive).collect();
        select_cap_rotation_plan(
            &rot_cfg,
            now_ms,
            self.last_rotation_ms,
            &incumbents,
            &inc_pair_eligible,
            &challengers,
            |releases, chal_slot| {
                let chal = chal_meta.iter().find(|m| m.slot_idx == chal_slot)?;
                let mut rel_metas = Vec::with_capacity(releases.len());
                for &(inc_slot, frac) in releases {
                    let inc = inc_meta.iter().find(|m| m.slot_idx == inc_slot)?;
                    rel_metas.push((inc.as_release_ref(), frac));
                }
                let post_rem =
                    telemetry.unlocked_cap_for_releases(&rel_metas, chal, now_ms, caps, policy)?;
                if !post_rem.is_finite() || post_rem + 1e-6 < chal.min_exec_usd {
                    return None;
                }
                if post_rem + 1e-6 < chal.requested_usd {
                    let re = estimate_fast_net_entry_edge_bp_with_policy(
                        &coords[chal_slot],
                        now_ms,
                        fx_provider,
                        Some(post_rem + 1e-6),
                        policy.funding_carry_ranking,
                    )?;
                    if !re.actionable
                        || !re.net_edge_bp.is_finite()
                        || re.net_edge_bp <= 0.0
                        || !re.executable_notional_usd.is_finite()
                        || re.executable_notional_usd + 1e-6 < chal.min_exec_usd
                    {
                        return None;
                    }
                    Some(UnlockedChallengerAllocation {
                        executable_notional_usd: re.executable_notional_usd.min(post_rem),
                        net_edge_bp: re.net_edge_bp,
                    })
                } else {
                    Some(UnlockedChallengerAllocation {
                        executable_notional_usd: chal.requested_usd.min(post_rem),
                        net_edge_bp: chal.full_net_edge_bp,
                    })
                }
            },
            |inc_slot, tranche_qty| {
                let inc = inc_meta.iter().find(|m| m.slot_idx == inc_slot)?;
                evaluate_incumbent_close_edges(
                    &inc.eval_p,
                    &inc.h_book,
                    inc.pos_sign,
                    tranche_qty,
                    inc.slippage_bps,
                )
            },
        )
    }
}
