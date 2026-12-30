//! Priority-challenger headroom reservation & batch ordering helpers (`Milestone 22 R2 P1-2`).
//!
//! Ensures that once an incumbent proactively rotates out to fund `challenger_slot_idx`,
//! non-qualifying flat peers cannot steal or phantom-block the unlocked headroom in bare FIFO
//! replay, `ReplayFlatRankingMode`, or `EdgePerQuotaAllocator` (with or without venue caps).

use super::super::venue_caps::{ActiveSymbolOverride, VenueHeadroom};
use super::super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;
use std::collections::BTreeMap;

/// Sort a same-timestamp FIFO batch (`flat_ranking_mode == None`), keeping Tier-1 open/active
/// symbols at the back for `pop()`, followed immediately by `priority_challenger`, then lower
/// symbol indices first.
pub(in crate::strategy::basis_replay) fn sort_fifo_batch<'a, K: portfolio::PortfolioKernel<'a>>(
    batch: &mut [(usize, BasisReplayFrame)],
    sessions: &[K],
    priority_challenger: Option<usize>,
) {
    batch.sort_by(|a, b| {
        sessions[a.0]
            .is_open_or_active()
            .cmp(&sessions[b.0].is_open_or_active())
            .then_with(|| {
                (priority_challenger == Some(a.0)).cmp(&(priority_challenger == Some(b.0)))
            })
            .then_with(|| b.0.cmp(&a.0))
    });
}

/// Populate a sparse `competitor_states` slice for only the active rotation challenger in bare
/// FIFO mode (`flat_ranking_mode == None && track02_allocator == None`).
pub(in crate::strategy::basis_replay) fn build_fifo_challenger_competitors<
    'a,
    K: portfolio::PortfolioKernel<'a>,
    F: Fn(usize, Option<SessionRegime>) -> SessionRegime,
>(
    sessions: &[K],
    observed_books: &[Option<(NormalizedLegBook, NormalizedLegBook)>],
    sym_last_regime: &[Option<SessionRegime>],
    eff_regime_for: F,
    now_ms: u64,
    sym_idx: usize,
    active_chal: Option<usize>,
) -> Vec<Option<same_kernel_portfolio::ReplayCompetitorState>> {
    let Some(chal) = active_chal.filter(|&c| c != sym_idx) else {
        return Vec::new();
    };
    let mut states = vec![None; sessions.len()];
    if let Some((vp, vh)) = observed_books.get(chal).and_then(|o| o.as_ref()) {
        states[chal] = sessions[chal].competitor_state(
            now_ms,
            vp,
            vh,
            eff_regime_for(chal, sym_last_regime[chal]),
        );
    }
    states
}

/// Give `active_rotation_challenger` first right of refusal on available margin AND portfolio
/// gross notional headroom in `EdgePerQuotaAllocator` without venue caps (`P1-2`, `R3 P1-1`).
/// Returns `Some(res)` if `ctx.sym_idx` IS the challenger; otherwise deducts the challenger's
/// reserved margin from `avail_margin` and one-side notional from `port_rem_one_side`.
pub(in crate::strategy::basis_replay) fn preallocate_priority_challenger_without_venue_caps(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    norm_cfg: EdgePerQuotaConfig,
    opps: &mut Vec<crate::strategy::track02_allocator::PairOpportunity>,
    avail_margin: &mut f64,
    port_rem_one_side: &mut Option<f64>,
    cap_margin: f64,
    downsizing: bool,
) -> Option<Option<f64>> {
    let chal_idx = ctx.active_rotation_challenger?;
    let chal_sym = &ctx.manifest.entries[chal_idx].symbol;
    let pos = opps.iter().position(|o| &o.symbol == chal_sym)?;
    let chal = opps.remove(pos);
    if !chal.actionable
        || !chal.net_expected_edge_bps.is_finite()
        || chal.net_expected_edge_bps < norm_cfg.min_net_edge_bps
        || !chal.requested_notional_usd.is_finite()
        || chal.requested_notional_usd <= 0.0
    {
        return (ctx.sym_idx == chal_idx).then_some(None);
    }
    let eff_req = match *port_rem_one_side {
        Some(p) if !p.is_finite() || p <= 1e-9 => {
            return (ctx.sym_idx == chal_idx).then_some(None);
        }
        Some(p) if !downsizing && chal.requested_notional_usd > p + 1e-6 => {
            return (ctx.sym_idx == chal_idx).then_some(None);
        }
        Some(p) => chal.requested_notional_usd.min(p),
        None => chal.requested_notional_usd,
    };
    let mult = if chal.is_off_hours {
        norm_cfg.off_hours_imr_multiplier
    } else {
        1.0
    };
    let eff_imr = (chal.base_imr_fraction * mult).max(1e-4);
    let max_sym = cap_margin * norm_cfg.max_single_symbol_quota_share;
    let sym_rem = (max_sym - chal.existing_symbol_margin_usd.max(0.0)).max(0.0);
    let alloc_margin = (eff_req * eff_imr).min(sym_rem).min(*avail_margin);
    let alloc_ntl = alloc_margin / eff_imr;
    if alloc_margin <= 1e-9
        || (!downsizing && alloc_ntl + 1e-6 < chal.requested_notional_usd)
        || (chal.min_executable_notional_usd > 0.0
            && alloc_ntl + 1e-9 < chal.min_executable_notional_usd)
    {
        return (ctx.sym_idx == chal_idx).then_some(None);
    }
    if ctx.sym_idx == chal_idx {
        return Some(Some(alloc_ntl));
    }
    *avail_margin = (*avail_margin - alloc_margin).max(0.0);
    if let Some(p) = port_rem_one_side.as_mut() {
        *p = (*p - alloc_ntl).max(0.0);
    }
    None
}

/// Reserve headroom unlocked for `active_rotation_challenger` in bare FIFO replay mode
/// (`flat_ranking_mode == None && track02_allocator == None`) so lower-index non-qualifying
/// peers cannot steal freed rotation capacity (`P1-2`).
#[allow(clippy::too_many_arguments)]
pub(in crate::strategy::basis_replay) fn apply_fifo_challenger_headroom_reservation(
    ctx: &same_kernel_portfolio::PortfolioGateContext<'_>,
    cand: &PortfolioEntryCandidate<'_>,
    active_full_usd: f64,
    active_override: ActiveSymbolOverride,
    port_rem_one_side: Option<f64>,
    eff_cap: &mut f64,
    downsized: &mut bool,
) -> Option<PortfolioEntryGateDecision> {
    let chal_idx = ctx.active_rotation_challenger?;
    if chal_idx == ctx.sym_idx
        || ctx
            .sym_rotation_reentry_until_ms
            .get(chal_idx)
            .is_some_and(|&u| ctx.frame.now_ms < u)
    {
        return None;
    }
    let (vp, vh) = ctx.observed_books.get(chal_idx)?.as_ref()?;
    if ctx
        .sym_last_declined_books
        .get(chal_idx)
        .copied()
        .flatten()
        .is_some_and(|(pr, hr)| pr == vp.receipt_ms && hr == vh.receipt_ms)
    {
        return None;
    }
    let comp = ctx.competitor_states.get(chal_idx).copied().flatten()?;
    let sibling_fx = replay_fx::resolve_sibling_fx_scales(
        &ctx.configs[chal_idx],
        ctx.observed_fx.get(chal_idx).copied().flatten(),
        ctx.frame.now_ms,
    )
    .ok()?;
    if !flat_ranking::sibling_lease_and_oracle_ok(
        &ctx.configs[chal_idx],
        vp,
        sibling_fx,
        ctx.observed_primary_lease_ok
            .get(chal_idx)
            .copied()
            .unwrap_or(true),
        ctx.observed_reference_oracle_px
            .get(chal_idx)
            .copied()
            .flatten(),
    ) {
        return None;
    }
    let downsizing = ctx.manifest.allow_remaining_headroom_downsizing;
    let empty = BTreeMap::new();
    let mut chal_ext = port_rem_one_side;
    if let Some(vc) = ctx.venue_caps.as_ref() {
        match vc.symbol_headroom_with_extra(chal_idx, active_override, &empty, &empty) {
            VenueHeadroom::Blocked => return None,
            VenueHeadroom::Capped(v) => chal_ext = Some(chal_ext.map_or(v, |p| p.min(v))),
            VenueHeadroom::Unbounded => {}
        }
    }
    let score = same_kernel_portfolio::score_visible_replay_competitor_with_state(
        &ctx.configs[chal_idx],
        ctx.frame.now_ms,
        vp,
        vh,
        ctx.sym_reserved_gross[chal_idx],
        chal_ext,
        comp,
        sibling_fx,
        ctx.observed_funding_clock.get(chal_idx).copied().flatten(),
        ctx.manifest.funding_carry_ranking,
        downsizing,
        downsizing || ctx.venue_caps.is_some(),
    )?;
    let claimed = score.executable_notional_usd;
    if !claimed.is_finite() || claimed <= 1e-9 {
        return None;
    }
    let mut spare = port_rem_one_side.map(|p| (p - claimed).max(0.0));
    if let Some(vc) = ctx.venue_caps.as_ref() {
        let (mut extra_n, mut extra_m) = (BTreeMap::new(), BTreeMap::new());
        vc.record_virtual_allocation(chal_idx, claimed, &mut extra_n, &mut extra_m);
        match vc.symbol_headroom_with_extra(ctx.sym_idx, active_override, &extra_n, &extra_m) {
            VenueHeadroom::Blocked => return Some(PortfolioEntryGateDecision::Block),
            VenueHeadroom::Capped(v) => spare = Some(spare.map_or(v, |p| p.min(v))),
            VenueHeadroom::Unbounded => {}
        }
    }
    let rem = spare?;
    if !downsizing {
        return (rem + 1e-6 < active_full_usd).then_some(PortfolioEntryGateDecision::Block);
    }
    let min_u = cand.min_executable_usd?;
    if rem <= 1e-9 || rem + 1e-6 < min_u {
        return Some(PortfolioEntryGateDecision::Block);
    }
    if rem + 1e-6 < *eff_cap {
        let Some(aq) = ctx.configs[ctx.sym_idx]
            .constraints
            .downsize_paired_entry_qty(
                cand.qty,
                cand.primary_book,
                cand.hedge_book,
                cand.direction_primary_buy,
                cand.primary_limit_px,
                cand.hedge_limit_px,
                cand.extra_px_floor,
                cand.passive_primary_limit_px,
                rem,
            )
        else {
            return Some(PortfolioEntryGateDecision::Block);
        };
        if !flat_ranking::no_allocator_entry_passes_carry_floor(ctx, cand, Some(aq)) {
            return Some(PortfolioEntryGateDecision::Block);
        }
        *eff_cap = rem;
        *downsized = true;
    }
    None
}

impl<'a> ReplayRunner<'a> {
    /// Evaluate an optional portfolio entry gate and downsize `qty` in place on `AllowCapped`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::strategy::basis_replay) fn apply_portfolio_entry_gate(
        &self,
        allow_fn: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
        frame: &BasisReplayFrame,
        pm: f64,
        hm: f64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        direction_primary_buy: bool,
        qty: &mut Decimal,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        candidate_usd: f64,
        raw_edge_bp: f64,
        req_edge_bp: f64,
    ) -> std::result::Result<bool, ()> {
        let orig_qty = *qty;
        let vwap_raw =
            crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                vis_p,
                vis_h,
                direction_primary_buy,
                primary_limit_px,
                hedge_limit_px,
                orig_qty,
            );
        let eff_regime =
            same_kernel_portfolio::same_kernel_regime(self.cfg, frame.now_ms, frame.regime);
        let active_reserved_by_leg = self.reserved_notional_by_leg_at(pm, hm);
        let p_mid_dec = (frame.primary.bid_px + frame.primary.ask_px)
            * Decimal::new(5, 1)
            * self.primary_mtm_scale();
        let h_mid_dec = (frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1);
        let active_equity_delta_by_leg = self.mid_equity_delta_by_leg_at(p_mid_dec, h_mid_dec);
        let decision = allow_fn(same_kernel_portfolio::make_entry_candidate(
            self.cfg,
            eff_regime,
            candidate_usd,
            raw_edge_bp,
            req_edge_bp,
            vwap_raw,
            direction_primary_buy,
            orig_qty,
            primary_limit_px,
            hedge_limit_px,
            vis_p,
            vis_h,
            active_reserved_by_leg,
            active_equity_delta_by_leg,
        ));
        match decision {
            PortfolioEntryGateDecision::Allow => Ok(false),
            PortfolioEntryGateDecision::AllowCapped(cap_usd) => {
                let Some(next_q) = self.cfg.constraints.downsize_paired_entry_qty(
                    orig_qty,
                    vis_p,
                    vis_h,
                    direction_primary_buy,
                    primary_limit_px,
                    hedge_limit_px,
                    None,
                    None,
                    cap_usd,
                ) else {
                    return Err(());
                };
                *qty = next_q;
                Ok(next_q < orig_qty)
            }
            PortfolioEntryGateDecision::Block => Err(()),
        }
    }
}

impl<'a> ReplaySession<'a> {
    /// Filled + worst-case in-flight entry & cancel-entry reserved notional split by `(primary, hedge)`.
    pub(in crate::strategy::basis_replay) fn current_reserved_notional_by_leg(&self) -> (f64, f64) {
        self.runner
            .reserved_notional_by_leg_at(self.last_pm, self.last_hm)
    }
}

/// Stateful per-replay rotation cooldown, priority-challenger, and resting passive preempt tracker.
pub(in crate::strategy::basis_replay) struct ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) last_rotation_ms: Option<u64>,
    pub(in crate::strategy::basis_replay) reentry_until_ms: Vec<u64>,
    active_challenger: Option<(usize, usize, u64)>,
    pending_passive_preempt: Option<(usize, usize)>,
}

impl ReplayRotationTracker {
    pub(in crate::strategy::basis_replay) fn new(n: usize) -> Self {
        Self {
            last_rotation_ms: None,
            reentry_until_ms: vec![0_u64; n],
            active_challenger: None,
            pending_passive_preempt: None,
        }
    }

    pub(in crate::strategy::basis_replay) fn batch_active_challenger<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &mut self,
        batch_ms: u64,
        sessions: &[K],
    ) -> Option<usize> {
        if let Some((_, chal_i, until_ms)) = self.active_challenger
            && (batch_ms >= until_ms || sessions[chal_i].is_open_or_active())
        {
            self.active_challenger = None;
        }
        self.active_challenger.map(|(_, c, _)| c)
    }

    pub(in crate::strategy::basis_replay) fn can_plan_batch<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &self,
        sessions: &[K],
    ) -> bool {
        !self.pending_passive_preempt.is_some_and(|(inc, _)| {
            sessions[inc].has_resting_passive_exit() || sessions[inc].has_latched_passive_rotation()
        })
    }

    pub(in crate::strategy::basis_replay) fn is_pending_passive_preempt_target(
        &self,
        sym_idx: usize,
    ) -> bool {
        self.pending_passive_preempt
            .is_some_and(|(inc, _)| inc == sym_idx)
    }

    pub(in crate::strategy::basis_replay) fn update_pending_passive_preempt_challenger(
        &mut self,
        inc: usize,
        chal: usize,
    ) {
        if self.pending_passive_preempt.is_some_and(|(i, _)| i == inc) {
            self.pending_passive_preempt = Some((inc, chal));
        }
    }

    pub(in crate::strategy::basis_replay) fn active_challenger_for_step<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &self,
        now_ms: u64,
        sessions: &[K],
    ) -> Option<usize> {
        self.active_challenger
            .and_then(|(_, c, u)| (now_ms < u && !sessions[c].is_open_or_active()).then_some(c))
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::strategy::basis_replay) fn on_symbol_stepped<
        'a,
        K: portfolio::PortfolioKernel<'a>,
    >(
        &mut self,
        sym_idx: usize,
        now_ms: u64,
        cooldown_ms: u64,
        batch_rot_plan: Option<crate::strategy::basis_rotation::RotationDecision>,
        sessions: &[K],
        before_rot_emitted: u64,
        before_rot_preempts: u64,
        prev_abs_inv: Decimal,
        new_abs_inv: Decimal,
    ) -> bool {
        let mut rot_dispatched = false;
        let inv_reduced = new_abs_inv < prev_abs_inv;
        let arm = |this: &mut Self, inc: usize, chal: usize| {
            let until = now_ms.saturating_add(cooldown_ms);
            this.last_rotation_ms = Some(now_ms);
            this.reentry_until_ms[inc] = this.reentry_until_ms[inc].max(until);
            this.active_challenger = Some((inc, chal, until));
        };
        if let Some((inc, chal)) = self.pending_passive_preempt
            && sym_idx == inc
            && !sessions[inc].has_resting_passive_exit()
            && !sessions[inc].has_latched_passive_rotation()
        {
            self.pending_passive_preempt = None;
            if sessions[inc].cap_rotation_exits_emitted() > before_rot_emitted
                || inv_reduced
                || sessions[inc].has_in_flight_exit()
            {
                arm(self, inc, chal);
                rot_dispatched = true;
            }
        } else if let Some(dec) = batch_rot_plan.filter(|d| d.incumbent_slot_idx == sym_idx) {
            let emitted = sessions[sym_idx].cap_rotation_exits_emitted() > before_rot_emitted;
            let preempted = sessions[sym_idx].cap_rotation_passive_preempts() > before_rot_preempts;
            if emitted && (inv_reduced || sessions[sym_idx].has_in_flight_exit()) {
                self.pending_passive_preempt = None;
                arm(self, sym_idx, dec.challenger_slot_idx);
                rot_dispatched = true;
            } else if preempted {
                if sessions[sym_idx].has_resting_passive_exit()
                    || sessions[sym_idx].has_latched_passive_rotation()
                {
                    self.pending_passive_preempt = Some((sym_idx, dec.challenger_slot_idx));
                } else if inv_reduced || sessions[sym_idx].has_in_flight_exit() {
                    self.pending_passive_preempt = None;
                    arm(self, sym_idx, dec.challenger_slot_idx);
                    rot_dispatched = true;
                }
            }
        }
        if let Some((inc_i, chal_i, _)) = self.active_challenger
            && sym_idx == chal_i
            && !sessions[inc_i].has_in_flight_exit()
        {
            self.active_challenger = None;
        }
        rot_dispatched
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(in crate::strategy::basis_replay) fn imminent_funding_preempts_resting_exit(
        &self,
        frame: &BasisReplayFrame,
        remaining_qty: Decimal,
    ) -> bool {
        let fs = &self.cfg.core.funding_settlement;
        if !fs.enabled || !fs.imminent_exit.enabled || !fs.imminent_exit.force_ioc {
            return false;
        }
        let pos_sign: i8 = if self.inv_primary > self.dust {
            1
        } else if self.inv_primary < -self.dust {
            -1
        } else {
            return false;
        };
        let now_ms = frame.now_ms;
        let eff_regime = same_kernel_portfolio::same_kernel_regime(self.cfg, now_ms, frame.regime);
        let (eff_band_exit_bp, eff_slippage_bps) = match self.cfg.core.session_bands {
            Some(bands) if bands.enabled => {
                let b = bands.active_band(eff_regime);
                (b.exit_bp, b.slippage_bps)
            }
            _ => (self.cfg.core.exit_bp, self.cfg.core.slippage_bps),
        };
        let clock = self
            .decision_feed_override
            .map_or(frame.funding_clock, |(_, fc)| fc);
        let p_scale = if self.fx_enabled() {
            let Some(scales) = self.st.current_eval_fx_scales else {
                return false;
            };
            scales.for_primary_side(pos_sign < 0)
        } else {
            Decimal::ONE
        };
        let books = self
            .last_visible_primary
            .as_ref()
            .zip(self.last_visible_hedge.as_ref())
            .and_then(|(p, h)| {
                self.cfg
                    .core
                    .book_problem(now_ms, p, h)
                    .is_none()
                    .then_some((p, h, p_scale))
            });
        crate::strategy::basis_funding_ranking::should_preempt_resting_passive_exit_for_imminent_funding(
            fs,
            clock,
            now_ms,
            pos_sign,
            eff_band_exit_bp,
            eff_slippage_bps,
            remaining_qty,
            books,
        )
    }

    pub(in crate::strategy::basis_replay) fn cap_rotation_preempts_resting_exit(
        &self,
        frame: &BasisReplayFrame,
        ov: crate::strategy::basis_rotation::RotationExitOverride,
    ) -> bool {
        if !ov.force_ioc
            || self.inv_primary.abs() <= self.dust
            || (self.inv_primary + self.inv_hedge).abs() > self.dust
        {
            return false;
        }
        let pos_sign: i8 = if self.inv_primary > self.dust { 1 } else { -1 };
        let Ok(full_close_qty) = quantize_shared_step_qty(
            self.inv_primary.abs().min(self.inv_hedge.abs()),
            self.cfg.constraints.primary_step_size,
            self.cfg.constraints.hedge_step_size,
        ) else {
            return false;
        };
        let check_qty = ov
            .max_close_qty
            .map_or(full_close_qty, |q| full_close_qty.min(q));
        if check_qty <= self.dust {
            return false;
        }
        let now_ms = frame.now_ms;
        let eff_regime = same_kernel_portfolio::same_kernel_regime(self.cfg, now_ms, frame.regime);
        let eff_slippage_bps = match self.cfg.core.session_bands {
            Some(bands) if bands.enabled => bands.active_band(eff_regime).slippage_bps,
            _ => self.cfg.core.slippage_bps,
        };
        let (Some(p), Some(h)) = (
            self.last_visible_primary.as_ref(),
            self.last_visible_hedge.as_ref(),
        ) else {
            return false;
        };
        if self.cfg.core.book_problem(now_ms, p, h).is_some() {
            return false;
        }
        let eval_p = if self.fx_enabled() {
            let Some(scales) = self.st.current_eval_fx_scales else {
                return false;
            };
            let Ok(scaled) = crate::strategy::pair_basis::scale_book_prices_sided(p, scales) else {
                return false;
            };
            if self.cfg.core.book_problem(now_ms, &scaled, h).is_some() {
                return false;
            }
            scaled
        } else {
            p.clone()
        };
        crate::strategy::basis_rotation::evaluate_incumbent_close_edges(
            &eval_p,
            h,
            pos_sign,
            check_qty,
            eff_slippage_bps,
        )
        .is_some_and(|(l1, l2)| l1 >= ov.target_exit_bp && l2 >= ov.target_exit_bp)
    }
}

impl<'a> portfolio::PortfolioKernel<'a> for same_kernel::SameKernelSession<'a> {
    fn open(
        cfg: &'a BasisReplayConfig,
        shared: Option<SharedBudgetHandle>,
        index: usize,
    ) -> Result<Self> {
        Self::new_with_budgets(cfg, shared, index)
    }
    fn bursts(&mut self) -> &mut VecDeque<SyntheticRateLimitBurst> {
        &mut self.pending_bursts
    }
    fn refuse(&mut self, burst: SyntheticRateLimitBurst) {
        self.trigger_rate_limit(burst);
    }
    fn is_open_or_active(&self) -> bool {
        !self.no_open_orders()
            || !self.pending_cancels.is_empty()
            || !self.inv_primary.is_zero()
            || !self.inv_hedge.is_zero()
    }
    fn is_entry_persistence_armed(&self) -> bool {
        self.engine.core().is_entry_persistence_armed()
    }
    fn has_in_flight_exit(&self) -> bool {
        self.pending_orders.iter().any(|o| {
            matches!(
                o.kind,
                SameKernelOrderKind::Leg1 { is_entry: false }
                    | SameKernelOrderKind::Leg2 { is_exit: true, .. }
            )
        }) || self.has_resting_passive_exit()
            || self.has_latched_passive_rotation()
    }
    fn has_resting_passive_exit(&self) -> bool {
        self.st
            .resting_leg1
            .iter()
            .any(|r| matches!(r.order.kind, SameKernelOrderKind::Leg1 { is_entry: false }))
    }
    fn has_latched_passive_rotation(&self) -> bool {
        self.latched_passive_rotation_override.is_some()
    }
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.delayed_books_at(at)
    }
    fn set_rotation_exit_override(
        &mut self,
        ov: Option<crate::strategy::basis_rotation::RotationExitOverride>,
    ) {
        self.pending_rotation_exit_override = ov;
    }
    fn set_latched_passive_rotation_override(
        &mut self,
        ov: Option<crate::strategy::basis_rotation::RotationExitOverride>,
    ) {
        self.latched_passive_rotation_override = ov;
    }
    fn cap_rotation_exits_emitted(&self) -> u64 {
        self.engine.core().counters.cap_rotation_exits_emitted
    }
    fn cap_rotation_passive_preempts(&self) -> u64 {
        self.st.cap_rotation_passive_preempts
    }
    fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
        allow_resting_passive: bool,
        revalidate_canceling: bool,
    ) -> Option<rotation::ReplayIncumbentState> {
        same_kernel::SameKernelSession::open_incumbent_snapshot(
            self,
            now_ms,
            vis_p,
            vis_h,
            regime,
            allow_resting_passive,
            revalidate_canceling,
        )
    }
    fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<same_kernel_portfolio::ReplayCompetitorState> {
        same_kernel::SameKernelSession::competitor_state(self, now_ms, vis_p, vis_h, regime)
    }
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
    ) -> Result<()> {
        self.step_frame_with_gate(frame, Some(gate))
    }
    fn metrics(&self) -> portfolio::Metrics {
        let (reserved_primary, reserved_hedge) = self.current_reserved_notional_by_leg();
        let (equity_primary, equity_hedge) = self.current_mid_equity_delta_by_leg();
        portfolio::Metrics {
            gross: self.current_gross_notional_usd(),
            abs_inv: self.inv_primary.abs() + self.inv_hedge.abs(),
            reserved_primary,
            reserved_hedge,
            entry_reserved: self.current_entry_reserved_gross_notional_usd(),
            equity_primary,
            equity_hedge,
        }
    }
    fn finish(
        self,
    ) -> Result<(
        BasisReplayReport,
        same_kernel_portfolio::PortfolioSymbolFinishStats,
    )> {
        self.finalize_with_portfolio_stats()
    }
}
