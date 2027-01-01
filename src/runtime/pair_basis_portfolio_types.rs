//! Public report and risk-cap policy types for [`super::run_guarded_portfolio_loop_with_policy`].

use super::config::{PortfolioFlatRankingMode, PortfolioNotionalCapBasis};
use crate::runtime::venue_port::PairCapabilityAudit;
use crate::strategy::basis_funding_ranking::FundingCarryRankingConfig;
use crate::strategy::basis_rotation::{CapRotationConfig, RotationAttributionSummary};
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
    #[serde(default)]
    pub total_cap_rotation_passive_preempts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_attribution: Option<RotationAttributionSummary>,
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
    let mut total_cap_rotation_passive_preempts = 0_u64;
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
        total_cap_rotation_passive_preempts += slot.metrics.cap_rotation_passive_preempts;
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
        total_cap_rotation_passive_preempts,
        rotation_attribution: None,
        total_fx_blocks,
        fx_block_reasons: total_fx_block_reasons,
        total_budget_blocks,
        budget_block_reasons: total_budget_block_reasons,
        total_shm_hits,
        total_rest_fallbacks,
        pairs,
    }
}

impl PortfolioShadowReport {
    #[must_use]
    pub(crate) fn with_rotation_attribution(
        mut self,
        rotation_attribution: Option<RotationAttributionSummary>,
    ) -> Self {
        self.rotation_attribution = rotation_attribution;
        self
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_attribution: Option<RotationAttributionSummary>,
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
    pub slot_caps: super::PortfolioSlotCaps,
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

/// Give `chal_idx` first right of refusal ahead of all other flat slots in `slice` while
/// preserving Tier-1 priority for open positions, active passive exits, and confirmed residuals.
pub(in crate::runtime::pair_basis_portfolio) fn promote_challenger_after_open_slots<
    P: crate::runtime::venue_port::VenuePort,
    H: crate::runtime::venue_port::VenuePort,
>(
    slice: &mut [usize],
    coords: &[crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
    chal_idx: Option<usize>,
) {
    let Some(chal) = chal_idx else {
        return;
    };
    if coords
        .get(chal)
        .is_none_or(|c| c.has_open_position() || c.has_active_passive_exit())
    {
        return;
    }
    let Some(chal_pos) = slice.iter().position(|&s| s == chal) else {
        return;
    };
    let Some(first_flat) = slice.iter().position(|&s| {
        let c = &coords[s];
        !c.has_open_position()
            && !c.has_active_passive_exit()
            && c.confirmed_unplanned_residual_since_ms().is_none()
    }) else {
        return;
    };
    if chal_pos > first_flat {
        slice[first_flat..=chal_pos].rotate_right(1);
    }
}

/// Apply virtual notional, venue-open, open-slot, and booked intra-window margin releases
/// when a `dry_run` shadow sweep emits `ShadowSignal { action_kind: "exit_pair_ioc", .. }` (`P1-1`).
#[allow(clippy::too_many_arguments)]
pub(in crate::runtime::pair_basis_portfolio) fn apply_shadow_virtual_exit_release<
    P: crate::runtime::venue_port::VenuePort,
    H: crate::runtime::venue_port::VenuePort,
>(
    coord: &crate::strategy::pair_basis::PairBasisCoordinator<P, H>,
    telemetry: &super::telemetry::PortfolioTelemetry,
    qty: Option<rust_decimal::Decimal>,
    p_venue: &'static str,
    h_venue: &'static str,
    per_leg: bool,
    virtual_agg_one_side_usd: &mut f64,
    virtual_venue_open: &mut BTreeMap<&'static str, f64>,
    virtual_venue_margin: &mut BTreeMap<&'static str, f64>,
    virtual_open_pairs_delta: &mut isize,
    virtual_venue_open_slots_delta: &mut [isize; super::slot_caps::VENUE_SLOT_CAP_LEN],
) -> bool {
    use rust_decimal::Decimal;
    use rust_decimal::prelude::ToPrimitive;
    let open_ntl = coord.open_notional_usd();
    let inv_abs = coord
        .core()
        .inv_primary()
        .abs()
        .max(coord.core().inv_hedge().abs());
    if !open_ntl.is_finite() || open_ntl <= 0.0 || inv_abs <= Decimal::ZERO {
        return false;
    }
    let cfg = coord.config();
    let dust = cfg.primary.step_size.min(cfg.hedge.step_size) * Decimal::new(5, 1);
    let frac = match qty {
        Some(q) if q > Decimal::ZERO && (inv_abs - q).abs() <= dust => 1.0,
        Some(q) if q > Decimal::ZERO => (q / inv_abs).to_f64().unwrap_or(1.0).clamp(0.0, 1.0),
        _ => return false,
    };
    let released_ntl = open_ntl * frac;
    if !released_ntl.is_finite() || released_ntl <= 0.0 {
        return false;
    }
    *virtual_agg_one_side_usd -= released_ntl;
    *virtual_venue_open.entry(p_venue).or_insert(0.0) -= released_ntl;
    if per_leg || h_venue != p_venue {
        *virtual_venue_open.entry(h_venue).or_insert(0.0) -= released_ntl;
    }
    if frac >= 1.0 - 1e-9 {
        super::slot_caps::apply_shadow_virtual_slot_delta(
            virtual_open_pairs_delta,
            virtual_venue_open_slots_delta,
            p_venue,
            h_venue,
            -1,
        );
    }
    let rel_p = telemetry.slot_booked_intra_margin(&cfg.pair_id, p_venue) * frac;
    if rel_p.is_finite() && rel_p > 0.0 {
        *virtual_venue_margin.entry(p_venue).or_insert(0.0) -= rel_p;
    }
    if h_venue != p_venue {
        let rel_h = telemetry.slot_booked_intra_margin(&cfg.pair_id, h_venue) * frac;
        if rel_h.is_finite() && rel_h > 0.0 {
            *virtual_venue_margin.entry(h_venue).or_insert(0.0) -= rel_h;
        }
    }
    true
}

/// Bound total sleep by a monotonic checkpoint even if individual timers wake late.
pub(in crate::runtime::pair_basis_portfolio) async fn sleep_interruptible(
    shutdown: &crate::runtime::app_harness::ShutdownLatch,
    duration: std::time::Duration,
) {
    let start = tokio::time::Instant::now();
    while !shutdown.is_triggered() {
        let rem = duration.saturating_sub(start.elapsed());
        if rem.is_zero() {
            break;
        }
        tokio::time::sleep(rem.min(std::time::Duration::from_millis(50))).await;
    }
}

pub(in crate::runtime::pair_basis_portfolio) fn next_passive_wake_at<
    P: crate::runtime::venue_port::VenuePort,
    H: crate::runtime::venue_port::VenuePort,
>(
    coords: &[crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
) -> Option<std::time::Instant> {
    coords
        .iter()
        .filter_map(crate::strategy::pair_basis::PairBasisCoordinator::next_passive_wake_at)
        .min()
}

/// Borrowed portfolio rotation context shared by live and shadow slot sweeps (`P1-2`).
pub(in crate::runtime::pair_basis_portfolio) struct RotationStepCtx<'a> {
    pub(in crate::runtime::pair_basis_portfolio) telemetry:
        &'a super::telemetry::PortfolioTelemetry,
    pub(in crate::runtime::pair_basis_portfolio) daily_loss: &'a crate::daily_loss::DailyLossGuard,
    pub(in crate::runtime::pair_basis_portfolio) external_daily_loss:
        Option<&'a crate::daily_loss::DailyLossGuard>,
    pub(in crate::runtime::pair_basis_portfolio) caps: PortfolioRiskCaps,
    pub(in crate::runtime::pair_basis_portfolio) policy: PortfolioLoopPolicy,
    pub(in crate::runtime::pair_basis_portfolio) slot_retry_after_ms: &'a [u64],
    pub(in crate::runtime::pair_basis_portfolio) virtual_overlay:
        Option<super::telemetry::VirtualSweepOverlay<'a>>,
}

impl RotationStepCtx<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) async fn step_slot_with_rotation<
        P: crate::runtime::venue_port::VenuePort,
        H: crate::runtime::venue_port::VenuePort,
        C: aleph_domain::Clock,
        F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote> + Send,
        G: FnMut(
                u64,
                crate::strategy::pair_basis::SlotValuation,
            ) -> crate::strategy::pair_basis::EntryGateDecision
            + Send,
    >(
        &self,
        idx: usize,
        remaining_slots: &[usize],
        dirty: &mut bool,
        rot_plan: &mut Option<crate::strategy::basis_rotation::RotationPlan>,
        coords: &mut [crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
        rotation_state: &mut super::telemetry::PortfolioRotationState,
        clock: &C,
        passive_reconcile_at: Option<tokio::time::Instant>,
        fx_provider: &mut F,
        gate: G,
    ) -> anyhow::Result<crate::strategy::pair_basis::PairStepOutcome> {
        coords[idx].set_funding_carry_ranking(self.policy.funding_carry_ranking);
        let now_ms = clock.now_unix_ms();
        if let Some(plan) = rot_plan.as_ref().filter(|p| p.first_leg_fired)
            && let Some(leg_b) = plan.leg_for_slot(idx)
        {
            if let Some(tightened) = rotation_state.is_second_leg_still_needed(
                leg_b,
                plan,
                coords,
                self.telemetry,
                self.daily_loss,
                self.caps,
                self.policy,
                self.slot_retry_after_ms,
                self.virtual_overlay,
                now_ms,
                fx_provider,
            ) {
                if let Some(plan) = rot_plan.as_mut() {
                    plan.set_leg_target_exit_bp(idx, tightened);
                }
            } else {
                *rot_plan = None;
            }
            *dirty = false;
        } else {
            self.refresh_plan_if_dirty(
                idx,
                remaining_slots,
                dirty,
                rot_plan,
                coords,
                rotation_state,
                now_ms,
                fx_provider,
            );
        }
        let rot_ov = rot_plan
            .as_ref()
            .and_then(|p| p.leg_for_slot(idx))
            .map(crate::strategy::basis_rotation::RotationDecision::to_exit_override);
        let before_primary = coords[idx].core().inv_primary();
        let balanced_before = before_primary == -coords[idx].core().inv_hedge();
        let before_rot_emitted = coords[idx].metrics().cap_rotation_exits_emitted;
        let before_rot_preempts = coords[idx].metrics().cap_rotation_passive_preempts;
        let before_open_ntl = coords[idx].open_notional_usd();
        let before_inv_abs = coords[idx]
            .core()
            .inv_primary()
            .abs()
            .max(coords[idx].core().inv_hedge().abs());
        coords[idx].set_rotation_exit_override(rot_ov);
        if let Some(due) = passive_reconcile_at {
            coords[idx].set_passive_reconcile_at(Some(due));
        }
        let mut step = coords[idx]
            .step_live_with_entry_gate(clock, &mut *fx_provider, self.external_daily_loss, gate)
            .await;
        coords[idx].set_rotation_exit_override(None);
        let mut step_rot_plan = rot_plan.clone();
        self.revalidate_passive_preempt(
            idx,
            coords,
            rotation_state,
            clock,
            fx_provider,
            &mut step,
            &mut step_rot_plan,
        )
        .await;
        let settle_ms = clock.now_unix_ms();
        let preempt_chal_still_actionable = if let Some(chal_idx) =
            rotation_state.pending_passive_preempt_challenger(idx)
            && !coords[idx].has_active_passive_exit()
            && !coords[idx].retried_after_zero_fill_passive_preempt()
            && matches!(
                step,
                Ok(
                    crate::strategy::pair_basis::PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        ..
                    } | crate::strategy::pair_basis::PairStepOutcome::ShadowSignal {
                        action_kind: "exit_pair_ioc",
                        ..
                    }
                )
            ) {
            rotation_state.is_challenger_actionable_now(
                chal_idx,
                coords,
                self.telemetry,
                self.daily_loss,
                self.caps,
                self.policy,
                self.slot_retry_after_ms,
                self.virtual_overlay,
                settle_ms,
                fx_provider,
            )
        } else {
            false
        };
        let leg_dispatched = rotation_state.record_step_rotation_outcome(
            idx,
            step_rot_plan.as_ref(),
            &coords[idx],
            step.as_ref().ok(),
            before_rot_emitted,
            before_rot_preempts,
            before_open_ntl,
            before_inv_abs,
            preempt_chal_still_actionable,
            settle_ms,
            self.policy.cap_rotation.cooldown_ms,
        );
        if rot_plan.as_ref().is_some_and(|p| p.contains_incumbent(idx)) {
            use crate::strategy::pair_basis::PairStepOutcome as Outcome;
            let after = coords[idx].core();
            let released = match step.as_ref() {
                Ok(Outcome::PairedExecuted {
                    kind: "exit",
                    first_filled,
                    second_filled,
                    orphan_unwound,
                    residual,
                    realized_edge_bps,
                    ..
                }) if first_filled == second_filled
                    && orphan_unwound.is_zero()
                    && residual.is_zero()
                    && after.inv_primary() == -after.inv_hedge()
                    && (after.inv_primary().is_zero()
                        || before_primary.is_sign_negative()
                            == after.inv_primary().is_sign_negative())
                    && before_inv_abs - after.inv_primary().abs() == *first_filled =>
                {
                    Some((*first_filled, *realized_edge_bps))
                }
                Ok(Outcome::ShadowSignal {
                    action_kind: "exit_pair_ioc",
                    qty: Some(q),
                    ..
                }) => Some((*q, None)),
                _ if coords[idx].has_active_passive_exit()
                    && before_primary == after.inv_primary()
                    && after.inv_primary() == -after.inv_hedge() =>
                {
                    coords[idx].pending_rotation_qty().map(|qty| (qty, None))
                }
                _ => None,
            };
            // A zero-fill preemption may have replaced the pair with a freshly
            // scored single exit. Only the dispatched plan can fund a sibling.
            let emitted = coords[idx].metrics().cap_rotation_exits_emitted > before_rot_emitted;
            *rot_plan = step_rot_plan
                .filter(|_| leg_dispatched && emitted && balanced_before)
                .and_then(|p| p.after_dispatch(idx, before_inv_abs, released));
        }
        step
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn refresh_plan_if_dirty<
        P: crate::runtime::venue_port::VenuePort,
        H: crate::runtime::venue_port::VenuePort,
        F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote>,
    >(
        &self,
        idx: usize,
        remaining_slots: &[usize],
        dirty: &mut bool,
        rot_plan: &mut Option<crate::strategy::basis_rotation::RotationPlan>,
        coords: &[crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
        rotation_state: &super::telemetry::PortfolioRotationState,
        now_ms: u64,
        fx_provider: &mut F,
    ) {
        if *dirty
            && rot_plan
                .as_ref()
                .is_some_and(|p| !p.first_leg_fired && p.contains_incumbent(idx))
        {
            *rot_plan = rotation_state.plan_tick_plan_with_overlay_and_allowed(
                coords,
                self.telemetry,
                self.daily_loss,
                self.caps,
                self.policy,
                self.slot_retry_after_ms,
                self.virtual_overlay,
                Some(remaining_slots),
                now_ms,
                fx_provider,
            );
            *dirty = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) async fn revalidate_passive_preempt<
        P: crate::runtime::venue_port::VenuePort,
        H: crate::runtime::venue_port::VenuePort,
        C: aleph_domain::Clock,
        F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote> + Send,
    >(
        &self,
        idx: usize,
        coords: &mut [crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
        rotation_state: &mut super::telemetry::PortfolioRotationState,
        clock: &C,
        fx_provider: &mut F,
        step: &mut anyhow::Result<crate::strategy::pair_basis::PairStepOutcome>,
        step_rot_plan: &mut Option<crate::strategy::basis_rotation::RotationPlan>,
    ) {
        if matches!(
            step,
            Ok(crate::strategy::pair_basis::PairStepOutcome::Hold { reason })
                if reason == "alo_cap_rotation_ioc"
        ) && rotation_state.take_pending_passive_preempt(idx).is_some()
            && !coords[idx].has_active_passive_exit()
            && !coords[idx].is_halted()
        {
            let re_ms = clock.now_unix_ms();
            if let Some(fresh_dec) = rotation_state
                .plan_tick_plan_with_overlay_and_allowed(
                    coords,
                    self.telemetry,
                    self.daily_loss,
                    self.caps,
                    self.policy,
                    self.slot_retry_after_ms,
                    self.virtual_overlay,
                    Some(&[idx]),
                    re_ms,
                    fx_provider,
                )
                .filter(|p| !p.is_pair())
                .and_then(|p| p.leg_for_slot(idx))
            {
                coords[idx].set_rotation_exit_override(Some(fresh_dec.to_exit_override()));
                *step = coords[idx]
                    .step_live_with_entry_gate(
                        clock,
                        fx_provider,
                        self.external_daily_loss,
                        |_, _| {
                            crate::strategy::pair_basis::EntryGateDecision::Block(
                                "cap_rotation_preempt_exit_only",
                            )
                        },
                    )
                    .await;
                coords[idx].set_rotation_exit_override(None);
                *step_rot_plan = Some(crate::strategy::basis_rotation::RotationPlan::single(
                    fresh_dec,
                ));
            }
        }
    }
}

impl super::telemetry::PortfolioTelemetry {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::pair_basis_portfolio) fn maybe_rerank_live_tail_with_rotation<
        P: crate::runtime::venue_port::VenuePort,
        H: crate::runtime::venue_port::VenuePort,
        F: FnMut(&str, &str, u64) -> Option<crate::strategy::pair_basis::FxQuote>,
    >(
        &self,
        pass: &super::telemetry::SlotPass,
        tail: &mut [usize],
        coords: &[crate::strategy::pair_basis::PairBasisCoordinator<P, H>],
        idx: usize,
        before_sib: super::telemetry::SlotSiblingState,
        should_rerank: bool,
        daily_loss: &crate::daily_loss::DailyLossGuard,
        caps: PortfolioRiskCaps,
        policy: PortfolioLoopPolicy,
        slot_retry_after_ms: &[u64],
        rotation_reentry_until_ms: &[u64],
        priority_challenger: Option<usize>,
        now_ms: u64,
        fx_provider: &mut F,
    ) {
        if tail.is_empty() {
            return;
        }
        if should_rerank
            || super::telemetry::SlotSiblingState::capture(&coords[idx])
                .changed_since(before_sib, now_ms)
        {
            let mut nb = self.ranking_budget_with_policy(
                coords,
                daily_loss,
                caps,
                policy,
                slot_retry_after_ms,
                None,
            );
            nb.rotation_reentry_until_ms = Some(rotation_reentry_until_ms);
            pass.rerank_tail_with_budget(tail, coords, now_ms, fx_provider, Some(nb));
        }
        promote_challenger_after_open_slots(tail, coords, priority_challenger);
    }
}
