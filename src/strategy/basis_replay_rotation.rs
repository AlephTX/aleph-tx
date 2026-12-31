//! Dual-kernel (`ReplaySession` & `SameKernelSession`) saturated-cap open-position
//! opportunity-cost rotation evaluator (`Milestone 22A`).
//!
//! Strictly causal: evaluates only open incumbents present in the current `batch` at `batch_ms`
//! against currently cap-blocked actionable flat siblings using their causally visible delayed
//! books, exact `VenueCapsView` post-close headroom (zeroing only the incumbent's reserved
//! notional/margin while preserving its realized equity delta), portfolio gross cap, and optional
//! `EdgePerQuotaAllocator` margin budgets.

use super::venue_caps::{ActiveSymbolOverride, VenueCapsView, VenueHeadroom};
use super::*;
#[path = "basis_replay_rotation_priority.rs"]
pub(super) mod priority;
use crate::strategy::basis_core::exit_sizing::l2::book_l2_order_valid;
use crate::strategy::basis_funding_ranking::{
    evaluate_imminent_adverse_funding_exit, funding_carry_adjustment_bps,
};
use crate::strategy::basis_rotation::{
    RotationChallengerCandidate, RotationDecision, RotationExitOverride,
    RotationIncumbentCandidate, UnlockedChallengerAllocation, build_incumbent_partial_spec,
    evaluate_incumbent_close_edges, evaluate_incumbent_l1_close_edge,
    select_cap_rotation_with_tranches,
};
use crate::strategy::pair_basis::scale_book_prices_sided;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;
use crate::strategy::track02_allocator::EdgePerQuotaAllocator;
pub(super) use priority::{
    ActiveEntryAccum, ReplayEntryFillSnapshot, ReplayRotationTracker,
    apply_fifo_challenger_headroom_reservation, build_fifo_challenger_competitors,
    compute_replay_entry_fill_snapshot, preallocate_priority_challenger_without_venue_caps,
    sort_fifo_batch,
};

impl<'a> portfolio::PortfolioKernel<'a> for ReplaySession<'a> {
    fn open(
        cfg: &'a BasisReplayConfig,
        shared: Option<SharedBudgetHandle>,
        index: usize,
    ) -> Result<Self> {
        Self::new(cfg, shared, index)
    }
    fn bursts(&mut self) -> &mut VecDeque<SyntheticRateLimitBurst> {
        &mut self.pending_bursts
    }
    fn refuse(&mut self, burst: SyntheticRateLimitBurst) {
        self.runner.trigger_rate_limit(burst);
    }
    fn is_open_or_active(&self) -> bool {
        self.runner.has_active_execution()
            || self.runner.entry_cycle.active
            || self.runner.exit_cycle.active
            || !self.runner.inv_primary.is_zero()
            || !self.runner.inv_hedge.is_zero()
    }
    fn is_entry_persistence_armed(&self) -> bool {
        self.runner.engine.is_entry_persistence_armed()
    }
    fn has_in_flight_exit(&self) -> bool {
        self.runner.has_in_flight_exit()
    }
    fn settled_exit_abs_inv(&self) -> Option<Decimal> {
        self.runner.settled_exit_abs_inv
    }
    fn has_in_flight_entry(&self) -> bool {
        self.runner.has_in_flight_entry()
    }
    fn pre_decision_entry_settled(&self) -> bool {
        self.runner.pre_decision_entry_settled
    }
    fn pre_decision_entry_fill(&self) -> Option<ReplayEntryFillSnapshot> {
        self.runner.pre_decision_entry_fill
    }
    fn post_decision_entry_fill(&self) -> Option<ReplayEntryFillSnapshot> {
        self.runner.last_step_entry_fill
    }
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.delayed_books_at(at)
    }
    fn set_rotation_exit_override(&mut self, ov: Option<RotationExitOverride>) {
        self.runner.pending_rotation_exit_override = ov;
    }
    fn cap_rotation_exits_emitted(&self) -> u64 {
        self.runner.engine.counters.cap_rotation_exits_emitted
    }
    fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
        _allow_resting_passive: bool,
        _revalidate_canceling: bool,
    ) -> Option<ReplayIncumbentState> {
        ReplaySession::open_incumbent_snapshot(self, now_ms, vis_p, vis_h, regime)
    }
    fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<same_kernel_portfolio::ReplayCompetitorState> {
        ReplaySession::competitor_state(self, now_ms, vis_p, vis_h, regime)
    }
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
    ) -> Result<()> {
        self.step_frame(frame, Some(gate))?;
        Ok(())
    }
    fn metrics(&self) -> portfolio::Metrics {
        let (reserved_primary, reserved_hedge) = self.current_reserved_notional_by_leg();
        let (equity_primary, equity_hedge) = self.current_mid_equity_delta_by_leg();
        portfolio::Metrics {
            gross: self.current_gross_notional_usd(),
            abs_inv: self.runner.inv_primary.abs() + self.runner.inv_hedge.abs(),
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
        self.finalize()
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ReplayIncumbentState {
    pub(super) inv_primary: Decimal,
    pub(super) inv_hedge: Decimal,
    pub(super) dust: Decimal,
    pub(super) entry_open_ms: u64,
    pub(super) open_notional_usd: f64,
    pub(super) regime: SessionRegime,
}

impl<'a> ReplaySession<'a> {
    pub(super) fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<ReplayIncumbentState> {
        if now_ms < self.cfg.window.eval_start_ms
            || now_ms > self.cfg.window.eval_end_ms
            || self.runner.has_active_execution()
            || self.runner.entry_cycle.active
            || self.runner.exit_cycle.active
            || self.runner.inv_primary.abs() <= self.runner.dust
            || (self.runner.inv_primary + self.runner.inv_hedge).abs() > self.runner.dust
            || !self
                .runner
                .engine
                .entry_refresh_ready(vis_p.receipt_ms, vis_h.receipt_ms)
        {
            return None;
        }
        if self.cfg.execution_latency.cancel_delay_ms > 0
            && self.runner.last_cancel_or_order_ms.is_some_and(|t| {
                now_ms < t.saturating_add(self.cfg.execution_latency.cancel_delay_ms)
            })
        {
            return None;
        }
        if now_ms < self.runner.synthetic_rate_limit_until_ms[0]
            || now_ms < self.runner.synthetic_rate_limit_until_ms[1]
            || !peek_replay_entry_budget(
                self.runner.primary_budget.as_ref(),
                self.runner.hedge_budget.as_ref(),
                now_ms,
            )
        {
            return None;
        }
        let open_ms = self.runner.engine.entry_open_ms()?;
        let gross = self.current_gross_notional_usd();
        let one_side = 0.5 * gross;
        (one_side.is_finite() && one_side > 0.0).then_some(ReplayIncumbentState {
            inv_primary: self.runner.inv_primary,
            inv_hedge: self.runner.inv_hedge,
            dust: self.runner.dust,
            entry_open_ms: open_ms,
            open_notional_usd: one_side,
            regime,
        })
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
        allow_resting_passive: bool,
        revalidate_canceling: bool,
    ) -> Option<ReplayIncumbentState> {
        let single_resting_exit = self.pending_orders.is_empty()
            && self.st.resting_leg1.len() == 1
            && matches!(
                self.st.resting_leg1[0].order.kind,
                SameKernelOrderKind::Leg1 { is_entry: false }
            )
            && self.st.resting_leg1[0].admitted
            && self.st.resting_leg1[0].filled.is_zero();
        let resting_passive_ok = single_resting_exit
            && ((allow_resting_passive && self.st.resting_leg1[0].cancel.is_none())
                || (revalidate_canceling && self.st.resting_leg1[0].cancel.is_some()));
        let orders_ok = self.no_open_orders() || resting_passive_ok;
        if now_ms < self.cfg.window.eval_start_ms
            || now_ms > self.cfg.window.eval_end_ms
            || !orders_ok
            || !self.pending_cancels.is_empty()
            || self.inv_primary.abs() <= self.dust
            || (self.inv_primary + self.inv_hedge).abs() > self.dust
            || !self
                .engine
                .core()
                .entry_refresh_ready(vis_p.receipt_ms, vis_h.receipt_ms)
        {
            return None;
        }
        if !resting_passive_ok
            && !revalidate_canceling
            && self.cfg.execution_latency.cancel_delay_ms > 0
            && self.last_cancel_or_order_ms.is_some_and(|t| {
                now_ms < t.saturating_add(self.cfg.execution_latency.cancel_delay_ms)
            })
        {
            return None;
        }
        if now_ms < self.synthetic_rate_limit_until_ms[0]
            || now_ms < self.synthetic_rate_limit_until_ms[1]
            || !peek_replay_entry_budget(
                self.primary_budget.as_ref(),
                self.hedge_budget.as_ref(),
                now_ms,
            )
            || !self.engine.peek_budget_entry_allowed(now_ms)
        {
            return None;
        }
        let open_ms = self.engine.core().entry_open_ms()?;
        let gross = self.current_gross_notional_usd();
        let one_side = 0.5 * gross;
        (one_side.is_finite() && one_side > 0.0).then_some(ReplayIncumbentState {
            inv_primary: self.inv_primary,
            inv_hedge: self.inv_hedge,
            dust: self.dust,
            entry_open_ms: open_ms,
            open_notional_usd: one_side,
            regime,
        })
    }
}

struct ReplayIncumbentMeta {
    sym_idx: usize,
    eval_p: NormalizedLegBook,
    vh: NormalizedLegBook,
    pos_sign: i8,
    eff_slippage_bps: f64,
}

struct ReplayChallengerMeta {
    sym_idx: usize,
    requested_usd: f64,
    min_req_usd: f64,
    full_net_edge_bp: f64,
    comp_state: same_kernel_portfolio::ReplayCompetitorState,
    sibling_fx: Option<crate::strategy::pair_basis::FxScaleTriple>,
}

#[allow(clippy::too_many_arguments)]
fn challenger_headroom_usd(
    manifest: &PortfolioReplayManifest,
    sym_reserved_gross: &[f64],
    sym_off_hours: &[bool],
    sym_imrs: &[f64],
    total_capital_usd: f64,
    vc_view: Option<&VenueCapsView<'_>>,
    chal_idx: usize,
    exclude_inc: Option<(usize, f64)>,
) -> Option<f64> {
    let gross_cap = manifest.portfolio_max_gross_notional_usd;
    let alloc_norm = manifest
        .track02_allocator
        .map(|ac| EdgePerQuotaAllocator::new(ac).config());
    if gross_cap.is_none() && vc_view.is_none() && alloc_norm.is_none() {
        return None;
    }

    let mut limit: Option<f64> = None;
    let mut tighten = |val: f64| -> bool {
        if !val.is_finite() || val <= 1e-9 {
            return false;
        }
        limit = Some(limit.map_or(val, |cur| cur.min(val)));
        true
    };

    let sym_gross_eff = |i: usize| match exclude_inc {
        Some((inc, frac)) if inc == i => {
            sym_reserved_gross[i] * (1.0 - frac.clamp(0.0, 1.0)).max(0.0)
        }
        _ => sym_reserved_gross[i],
    };
    let total_reserved: f64 = (0..sym_reserved_gross.len()).map(sym_gross_eff).sum();
    if let Some(cap) = gross_cap {
        let port_rem = 0.5 * (cap - total_reserved).max(0.0);
        if !tighten(port_rem) {
            return Some(0.0);
        }
    }

    if let Some(vc) = vc_view {
        let empty = BTreeMap::new();
        let ov = match exclude_inc {
            Some((inc, frac)) => {
                let keep = (1.0 - frac.clamp(0.0, 1.0)).max(0.0);
                ActiveSymbolOverride {
                    sym_idx: inc,
                    reserved_by_leg: (
                        vc.sym_reserved_primary[inc] * keep,
                        vc.sym_reserved_hedge[inc] * keep,
                    ),
                    eq_delta_by_leg: (vc.sym_eq_delta_primary[inc], vc.sym_eq_delta_hedge[inc]),
                }
            }
            None => ActiveSymbolOverride {
                sym_idx: chal_idx,
                reserved_by_leg: (
                    vc.sym_reserved_primary[chal_idx],
                    vc.sym_reserved_hedge[chal_idx],
                ),
                eq_delta_by_leg: (
                    vc.sym_eq_delta_primary[chal_idx],
                    vc.sym_eq_delta_hedge[chal_idx],
                ),
            },
        };
        match vc.symbol_headroom_with_extra(chal_idx, ov, &empty, &empty) {
            VenueHeadroom::Blocked => return Some(0.0),
            VenueHeadroom::Capped(v_rem) => {
                if !tighten(v_rem) {
                    return Some(0.0);
                }
            }
            VenueHeadroom::Unbounded => {}
        }
    }

    if let Some(ac) = alloc_norm {
        let sym_margin = |i: usize| {
            let mult = if sym_off_hours[i] {
                ac.off_hours_imr_multiplier
            } else {
                1.0
            };
            0.5 * sym_gross_eff(i) * sym_imrs[i] * mult
        };
        let used_margin: f64 = (0..sym_reserved_gross.len()).map(sym_margin).sum();
        let cap_margin = gross_cap.map_or(total_capital_usd * 0.20, |cap| 0.5 * cap * 0.20);
        let avail_margin = (cap_margin - used_margin).max(0.0);
        let chal_mult = if sym_off_hours[chal_idx] {
            ac.off_hours_imr_multiplier
        } else {
            1.0
        };
        let chal_imr = (sym_imrs[chal_idx] * chal_mult).max(1e-4);
        let sym_cap_rem = (cap_margin * ac.max_single_symbol_quota_share - sym_margin(chal_idx))
            .max(0.0)
            .min(avail_margin);
        let alloc_rem = sym_cap_rem / chal_imr;
        if !tighten(alloc_rem) {
            return Some(0.0);
        }
    }

    limit
}

pub(super) struct ReplayRotationInputs<'a> {
    pub(super) manifest: &'a PortfolioReplayManifest,
    pub(super) configs: &'a [BasisReplayConfig],
    pub(super) batch_ms: u64,
    pub(super) last_rotation_ms: Option<u64>,
    pub(super) sym_rotation_reentry_until_ms: &'a [u64],
    pub(super) sym_reserved_gross: &'a [f64],
    pub(super) sym_off_hours: &'a [bool],
    pub(super) sym_imrs: &'a [f64],
    pub(super) sym_last_regime: &'a [Option<SessionRegime>],
    pub(super) observed_books: &'a [Option<(NormalizedLegBook, NormalizedLegBook)>],
    pub(super) sym_last_declined_books: &'a [Option<(u64, u64)>],
    pub(super) observed_fx: &'a [Option<crate::strategy::pair_basis::FxQuote>],
    pub(super) observed_funding_clock: &'a [Option<FundingClockSample>],
    pub(super) observed_primary_lease_ok: &'a [bool],
    pub(super) observed_reference_oracle_px: &'a [Option<Decimal>],
    pub(super) vc_view: Option<&'a VenueCapsView<'a>>,
    pub(super) total_capital_usd: f64,
    pub(super) revalidate_canceling_slot: Option<usize>,
}

/// Evaluate whether any open balanced incumbent in `incumbent_indices` should proactively rotate
/// out at `batch_ms` to unlock a currently cap-blocked actionable flat sibling.
pub(super) fn select_replay_cap_rotation<'a, K: portfolio::PortfolioKernel<'a>>(
    inp: ReplayRotationInputs<'_>,
    sessions: &[K],
    incumbent_indices: &[usize],
) -> Option<RotationDecision> {
    let ReplayRotationInputs {
        manifest,
        configs,
        batch_ms,
        last_rotation_ms,
        sym_rotation_reentry_until_ms,
        sym_reserved_gross,
        sym_off_hours,
        sym_imrs,
        sym_last_regime,
        observed_books,
        sym_last_declined_books,
        observed_fx,
        observed_funding_clock,
        observed_primary_lease_ok,
        observed_reference_oracle_px,
        vc_view,
        total_capital_usd,
        revalidate_canceling_slot,
    } = inp;
    let rot_cfg = manifest.cap_rotation;
    if !rot_cfg.enabled || configs.len() < 2 {
        return None;
    }
    if manifest.portfolio_max_gross_notional_usd.is_none()
        && vc_view.is_none()
        && manifest.track02_allocator.is_none()
    {
        return None;
    }
    if let Some(prev) = last_rotation_ms
        && batch_ms < prev.saturating_add(rot_cfg.cooldown_ms)
    {
        return None;
    }

    let eff_regime_for = |i: usize| {
        if configs[i].use_dynamic_session_regime {
            session_regime_at(batch_ms)
        } else {
            sym_last_regime[i].unwrap_or(configs[i].tape_session_regime)
        }
    };

    let mut incumbents = Vec::new();
    let mut inc_meta = Vec::new();
    for &sym_idx in incumbent_indices {
        let Some((vp, vh)) = observed_books.get(sym_idx).and_then(|o| o.as_ref()) else {
            continue;
        };
        let eff_reg = eff_regime_for(sym_idx);
        let Some(snap) = sessions[sym_idx].open_incumbent_snapshot(
            batch_ms,
            vp,
            vh,
            eff_reg,
            rot_cfg.preempt_resting_passive_exit,
            revalidate_canceling_slot == Some(sym_idx),
        ) else {
            continue;
        };
        if batch_ms < snap.entry_open_ms
            || batch_ms - snap.entry_open_ms < rot_cfg.min_hold_dwell_ms
        {
            continue;
        }
        let cfg = &configs[sym_idx];
        let effective_core = same_kernel_orders::effective_core_with_roundtrip_fee_gate(cfg);
        if effective_core.book_problem(batch_ms, vp, vh).is_some()
            || !book_l2_order_valid(vp)
            || !book_l2_order_valid(vh)
        {
            continue;
        }
        let eval_p = if cfg.cross_stablecoin_fx.as_ref().is_some_and(|c| c.enabled) {
            let fx_res = replay_fx::resolve_frame_fx(
                cfg,
                observed_fx.get(sym_idx).copied().flatten(),
                batch_ms,
            );
            if fx_res.block_voluntary_exit || fx_res.corrupt_fx_fallback {
                continue;
            }
            let Ok(scaled) = scale_book_prices_sided(vp, fx_res.scales) else {
                continue;
            };
            if effective_core.book_problem(batch_ms, &scaled, vh).is_some() {
                continue;
            }
            scaled
        } else {
            vp.clone()
        };
        let Ok(close_qty) = quantize_shared_step_qty(
            snap.inv_primary.abs().min(snap.inv_hedge.abs()),
            cfg.constraints.primary_step_size,
            cfg.constraints.hedge_step_size,
        ) else {
            continue;
        };
        if close_qty <= snap.dust {
            continue;
        }
        let pos_sign: i8 = if snap.inv_primary > Decimal::ZERO {
            1
        } else {
            -1
        };
        let (eff_band_exit_bp, eff_slippage_bps) = match effective_core.session_bands {
            Some(bands) if bands.enabled => {
                let b = bands.active_band(snap.regime);
                (b.exit_bp, b.slippage_bps)
            }
            _ => (effective_core.exit_bp, effective_core.slippage_bps),
        };
        let Some(close_l1_edge_bp) = evaluate_incumbent_l1_close_edge(&eval_p, vh, pos_sign) else {
            continue;
        };
        let close_l2_vwap_edge_bp =
            evaluate_incumbent_close_edges(&eval_p, vh, pos_sign, close_qty, eff_slippage_bps)
                .map(|(_, l2)| l2);
        if !rot_cfg.allow_partial_tranche && close_l2_vwap_edge_bp.is_none() {
            continue;
        }
        let fc = observed_funding_clock.get(sym_idx).copied().flatten();
        let funding_exit_adj_bp =
            crate::strategy::pair_basis::market_meta::funding_exit_adjustment_bps(
                &effective_core.funding_settlement,
                fc,
                pos_sign,
            );
        let eff_voluntary_exit_bp = evaluate_imminent_adverse_funding_exit(
            &effective_core.funding_settlement,
            fc,
            batch_ms,
            pos_sign,
            eff_band_exit_bp,
            eff_band_exit_bp + funding_exit_adj_bp,
        )
        .eff_exit_bp;
        let ppd = cfg
            .track02_extensions
            .map_or(24.0, |e| e.effective_funding_periods_per_day());
        let incumbent_carry_bps = if manifest.funding_carry_ranking.enabled {
            funding_carry_adjustment_bps(
                &manifest.funding_carry_ranking,
                fc,
                batch_ms,
                pos_sign > 0,
                ppd,
            )
        } else {
            0.0
        };
        let partial = rot_cfg
            .allow_partial_tranche
            .then(|| {
                build_incumbent_partial_spec(
                    &cfg.constraints,
                    close_qty,
                    snap.dust,
                    &eval_p,
                    vh,
                    pos_sign,
                )
            })
            .flatten();
        incumbents.push(RotationIncumbentCandidate {
            slot_idx: sym_idx,
            open_notional_usd: snap.open_notional_usd,
            hold_ms: batch_ms - snap.entry_open_ms,
            eff_voluntary_exit_bp,
            close_l1_edge_bp,
            close_l2_vwap_edge_bp,
            incumbent_carry_bps,
            partial,
        });
        inc_meta.push(ReplayIncumbentMeta {
            sym_idx,
            eval_p,
            vh: vh.clone(),
            pos_sign,
            eff_slippage_bps,
        });
    }
    if incumbents.is_empty() {
        return None;
    }

    let downsizing = manifest.allow_remaining_headroom_downsizing;
    let use_conservative = downsizing || vc_view.is_some();
    let alloc_min_edge = manifest
        .track02_allocator
        .map(|ac| EdgePerQuotaAllocator::new(ac).config().min_net_edge_bps);
    let mut challengers = Vec::new();
    let mut chal_meta = Vec::new();
    for j in 0..configs.len() {
        if sessions[j].is_open_or_active()
            || sym_rotation_reentry_until_ms
                .get(j)
                .is_some_and(|&until| batch_ms < until)
        {
            continue;
        }
        let Some((vp, vh)) = observed_books.get(j).and_then(|o| o.as_ref()) else {
            continue;
        };
        if sym_last_declined_books
            .get(j)
            .copied()
            .flatten()
            .is_some_and(|(pr, hr)| pr == vp.receipt_ms && hr == vh.receipt_ms)
        {
            continue;
        }
        let eff_reg = eff_regime_for(j);
        let Some(comp_state) = sessions[j].competitor_state(batch_ms, vp, vh, eff_reg) else {
            continue;
        };
        let Ok(sibling_fx) = replay_fx::resolve_sibling_fx_scales(
            &configs[j],
            observed_fx.get(j).copied().flatten(),
            batch_ms,
        ) else {
            continue;
        };
        if !flat_ranking::sibling_lease_and_oracle_ok(
            &configs[j],
            vp,
            sibling_fx,
            observed_primary_lease_ok.get(j).copied().unwrap_or(true),
            observed_reference_oracle_px.get(j).copied().flatten(),
        ) {
            continue;
        }
        let Some(full_score) = same_kernel_portfolio::score_visible_replay_competitor_with_state(
            &configs[j],
            batch_ms,
            vp,
            vh,
            sym_reserved_gross[j],
            None,
            comp_state,
            sibling_fx,
            observed_funding_clock.get(j).copied().flatten(),
            manifest.funding_carry_ranking,
            downsizing,
            use_conservative,
        ) else {
            continue;
        };
        if !full_score.net_edge_bp.is_finite()
            || full_score.net_edge_bp <= 0.0
            || alloc_min_edge.is_some_and(|m| full_score.net_edge_bp < m)
        {
            continue;
        }
        let min_req_usd = if downsizing {
            full_score.min_executable_notional_usd
        } else {
            full_score.executable_notional_usd
        };
        let Some(cur_rem) = challenger_headroom_usd(
            manifest,
            sym_reserved_gross,
            sym_off_hours,
            sym_imrs,
            total_capital_usd,
            vc_view,
            j,
            None,
        ) else {
            continue;
        };
        // Only rotate for challengers strictly blocked by current portfolio/venue/allocator caps.
        if cur_rem + 1e-6 >= min_req_usd {
            continue;
        }
        let eff_exit_bp = match configs[j].core.session_bands {
            Some(bands) if bands.enabled => bands.active_band(eff_reg).exit_bp,
            _ => configs[j].core.exit_bp,
        };
        challengers.push(RotationChallengerCandidate {
            slot_idx: j,
            net_edge_bp: full_score.net_edge_bp,
            expected_exit_bp_floor: eff_exit_bp.min(0.0),
            requested_notional_usd: full_score.executable_notional_usd,
            min_executable_notional_usd: min_req_usd,
        });
        chal_meta.push(ReplayChallengerMeta {
            sym_idx: j,
            requested_usd: full_score.executable_notional_usd,
            min_req_usd,
            full_net_edge_bp: full_score.net_edge_bp,
            comp_state,
            sibling_fx,
        });
    }
    if challengers.is_empty() {
        return None;
    }

    select_cap_rotation_with_tranches(
        &rot_cfg,
        batch_ms,
        last_rotation_ms,
        &incumbents,
        &challengers,
        |inc_idx, chal_idx, release_frac| {
            let meta = chal_meta.iter().find(|m| m.sym_idx == chal_idx)?;
            let post_rem = challenger_headroom_usd(
                manifest,
                sym_reserved_gross,
                sym_off_hours,
                sym_imrs,
                total_capital_usd,
                vc_view,
                chal_idx,
                Some((inc_idx, release_frac)),
            )?;
            if !post_rem.is_finite() || post_rem + 1e-6 < meta.min_req_usd {
                return None;
            }
            if downsizing && post_rem + 1e-6 < meta.requested_usd {
                let (vp, vh) = observed_books.get(chal_idx)?.as_ref()?;
                let re = same_kernel_portfolio::score_visible_replay_competitor_with_state(
                    &configs[chal_idx],
                    batch_ms,
                    vp,
                    vh,
                    sym_reserved_gross[chal_idx],
                    Some(post_rem),
                    meta.comp_state,
                    meta.sibling_fx,
                    observed_funding_clock.get(chal_idx).copied().flatten(),
                    manifest.funding_carry_ranking,
                    true,
                    use_conservative,
                )?;
                if !re.net_edge_bp.is_finite()
                    || re.net_edge_bp <= 0.0
                    || !re.executable_notional_usd.is_finite()
                    || re.executable_notional_usd + 1e-6 < meta.min_req_usd
                    || alloc_min_edge.is_some_and(|m| re.net_edge_bp < m)
                {
                    return None;
                }
                Some(UnlockedChallengerAllocation {
                    executable_notional_usd: re.executable_notional_usd.min(post_rem),
                    net_edge_bp: re.net_edge_bp,
                })
            } else {
                Some(UnlockedChallengerAllocation {
                    executable_notional_usd: meta.requested_usd.min(post_rem),
                    net_edge_bp: meta.full_net_edge_bp,
                })
            }
        },
        |inc_idx, tranche_qty| {
            let inc = inc_meta.iter().find(|m| m.sym_idx == inc_idx)?;
            evaluate_incumbent_close_edges(
                &inc.eval_p,
                &inc.vh,
                inc.pos_sign,
                tranche_qty,
                inc.eff_slippage_bps,
            )
        },
    )
}
