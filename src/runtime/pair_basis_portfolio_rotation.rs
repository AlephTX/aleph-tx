//! Live & shadow saturated-cap open-position opportunity-cost rotation controller
//! (`Milestone 22A`) plus shared portfolio sleep/passive-wake utilities.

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
use crate::runtime::pair_basis_portfolio::config::{
    PortfolioFlatRankingMode, PortfolioNotionalCapBasis,
};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::VenuePort;
use crate::strategy::basis_core::{NormalizedLegBook, quantize_shared_step_qty};
use crate::strategy::basis_funding_ranking::{
    evaluate_imminent_adverse_funding_exit, funding_carry_adjustment_bps,
};
use crate::strategy::basis_rotation::{
    RotationChallengerCandidate, RotationDecision, RotationIncumbentCandidate,
    UnlockedChallengerAllocation, build_incumbent_partial_spec, evaluate_incumbent_close_edges,
    evaluate_incumbent_l1_close_edge, select_cap_rotation_with_tranches,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, PairBasisCoordinator, effective_equity_after_reserve,
    scale_book_prices_sided,
};
use rust_decimal::Decimal;

struct IncumbentMeta {
    slot_idx: usize,
    pair_id: String,
    p_venue: &'static str,
    h_venue: &'static str,
    open_notional_usd: f64,
    eval_p: NormalizedLegBook,
    h_book: NormalizedLegBook,
    pos_sign: i8,
    slippage_bps: f64,
}

struct ChallengerMeta {
    slot_idx: usize,
    p_venue: &'static str,
    h_venue: &'static str,
    clip_usd: f64,
    min_entry_usd: f64,
    requested_usd: f64,
    min_exec_usd: f64,
    full_net_edge_bp: f64,
    eff_imr: f64,
    siblings: SiblingBudgetSnapshot,
    slot_val: crate::strategy::pair_basis::SlotValuation,
    extra_margin: (f64, f64),
    venue_deductions: (f64, f64),
}

impl PortfolioRotationState {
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
        let Some(coord) = coords.get(chal_idx) else {
            return false;
        };
        if coord.has_open_position()
            || coord.is_halted()
            || coord.entry_cooldown_active(now_ms)
            || self.is_reentry_blocked(chal_idx, now_ms)
            || slot_retry_after_ms.get(chal_idx).copied().unwrap_or(0) > now_ms
            || coord
                .incomplete_cash_or_reserve_entry_block(now_ms, None)
                .is_some()
        {
            return false;
        }
        let eff_eq = effective_equity_after_reserve(
            telemetry.total_equity_usd(),
            telemetry.portfolio_equity_deduction_usd(coords),
        );
        if daily_loss.would_breach(eff_eq, utc_day_from_ms(now_ms)) {
            return false;
        }
        let cfg = coord.config();
        let (p_venue, h_venue) = (cfg.primary.venue.as_str(), cfg.hedge.venue.as_str());
        if telemetry.venue_in_cooldown(p_venue, now_ms)
            || telemetry.venue_in_cooldown(h_venue, now_ms)
        {
            return false;
        }
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut siblings =
            SiblingBudgetSnapshot::capture_with_mode(coords, chal_idx, p_venue, h_venue, per_leg);
        let mut extra_margin = (0.0_f64, 0.0_f64);
        if let Some(ov) = virtual_overlay {
            siblings.agg_notional = (siblings.agg_notional + ov.agg_one_side_usd).max(0.0);
            if let Some(vo) = ov.venue_open {
                siblings.primary_venue_open = (siblings.primary_venue_open
                    + vo.get(p_venue).copied().unwrap_or(0.0))
                .max(0.0);
                siblings.hedge_venue_open =
                    (siblings.hedge_venue_open + vo.get(h_venue).copied().unwrap_or(0.0)).max(0.0);
            }
            if let Some(vm) = ov.venue_margin {
                extra_margin = (
                    vm.get(p_venue).copied().unwrap_or(0.0),
                    vm.get(h_venue).copied().unwrap_or(0.0),
                );
            }
        }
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
        let cap_opt = match telemetry.resolve_entry_budget_with_policy_and_deductions(
            siblings,
            coord.slot_valuation(),
            now_ms,
            cfg.clip_usd,
            min_entry_usd,
            (p_venue, h_venue),
            extra_margin,
            venue_deductions,
            caps,
            policy,
            Some(eff_imr),
        ) {
            EntryGateDecision::Allow => Some(cfg.clip_usd),
            EntryGateDecision::AllowCapped(c) => Some(c),
            EntryGateDecision::Block(_) => return false,
        };
        let Some(score) = estimate_fast_net_entry_edge_bp_with_policy(
            coord,
            now_ms,
            fx_provider,
            cap_opt.map(|c| c + 1e-6),
            policy.funding_carry_ranking,
        ) else {
            return false;
        };
        score.actionable && score.net_edge_bp.is_finite() && score.net_edge_bp > 0.0
    }

    /// Evaluate whether an open balanced incumbent should proactively rotate out on this tick
    /// to unlock a currently cap-blocked actionable flat challenger.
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
        self.plan_tick_with_overlay(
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

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn plan_tick_with_overlay<P, H, F>(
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
    ) -> Option<RotationDecision>
    where
        P: VenuePort,
        H: VenuePort,
        F: FnMut(&str, &str, u64) -> Option<FxQuote>,
    {
        let rot_cfg = policy.cap_rotation;
        if !rot_cfg.enabled || coords.len() < 2 {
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
            let max_unlocked = inc_meta
                .iter()
                .filter_map(|inc| {
                    telemetry
                        .unlocked_cap_for_release_fraction(inc, &meta, 1.0, now_ms, caps, policy)
                })
                .fold(0.0_f64, f64::max);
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

        select_cap_rotation_with_tranches(
            &rot_cfg,
            now_ms,
            self.last_rotation_ms,
            &incumbents,
            &challengers,
            |inc_slot, chal_slot, release_frac| {
                let inc = inc_meta.iter().find(|m| m.slot_idx == inc_slot)?;
                let chal = chal_meta.iter().find(|m| m.slot_idx == chal_slot)?;
                let post_rem = telemetry.unlocked_cap_for_release_fraction(
                    inc,
                    chal,
                    release_frac,
                    now_ms,
                    caps,
                    policy,
                )?;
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

    fn unlocked_cap_for_release_fraction(
        &self,
        inc: &IncumbentMeta,
        chal: &ChallengerMeta,
        release_frac: f64,
        now_ms: u64,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
    ) -> Option<f64> {
        let f = release_frac.clamp(0.0, 1.0);
        let rel_ntl = inc.open_notional_usd * f;
        let per_leg = uses_per_leg_venue_open(policy.flat_ranking_mode);
        let mut adj_sib = chal.siblings;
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
        let (window, total_open, p_open, h_open) =
            adj_sib.with_slot_mode(chal.slot_val, per_leg && chal.p_venue == chal.h_venue);
        if now_ms == 0 || !window.is_some_and(|(lo, hi)| now_ms >= lo && now_ms <= hi) {
            return None;
        }
        let scale = match policy.notional_cap_basis {
            PortfolioNotionalCapBasis::LegacyOneSide => 1.0,
            PortfolioNotionalCapBasis::TwoLegGross => 2.0,
        };
        let port_rem = (caps.portfolio_max_notional_usd / scale - total_open).max(0.0);
        if !port_rem.is_finite() || port_rem <= 1e-9 || port_rem + 1e-6 < chal.min_entry_usd {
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
        let rel_p =
            self.slot_booked_intra_margin(&inc.pair_id, chal.p_venue) * f - chal.extra_margin.0;
        let rel_h =
            self.slot_booked_intra_margin(&inc.pair_id, chal.h_venue) * f - chal.extra_margin.1;
        let p_rem = self.venue_headroom_with_released_margin(
            chal.p_venue,
            p_open,
            rel_p,
            chal.venue_deductions.0,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
        )?;
        let h_rem = self.venue_headroom_with_released_margin(
            chal.h_venue,
            h_open,
            rel_h,
            chal.venue_deductions.1,
            caps.max_venue_margin_util,
            caps.max_venue_leverage,
            margin_cap,
        )?;
        let cap = chal.clip_usd.min(port_rem).min(p_rem).min(h_rem);
        (cap.is_finite() && cap > 1e-9 && cap + 1e-6 >= chal.min_entry_usd).then_some(cap)
    }
}
