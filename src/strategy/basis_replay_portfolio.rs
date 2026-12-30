//! Chronological portfolio clock, venue budgets and capital shared by both replay engines.

use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;

pub(super) struct Metrics {
    pub(super) gross: f64,
    pub(super) reserved_primary: f64,
    pub(super) reserved_hedge: f64,
    pub(super) entry_reserved: f64,
    pub(super) equity_primary: f64,
    pub(super) equity_hedge: f64,
}

fn scheduled_refusal(
    mut burst: SyntheticRateLimitBurst,
    symbol: Option<usize>,
    first_ms: u64,
) -> (SyntheticRateLimitBurst, Option<usize>) {
    if burst.trigger_at_ms == 0 {
        burst.trigger_at_ms = first_ms;
    }
    (burst, symbol)
}

pub(super) trait PortfolioKernel<'a>: Sized {
    fn open(
        cfg: &'a BasisReplayConfig,
        shared: Option<SharedBudgetHandle>,
        index: usize,
    ) -> Result<Self>;
    fn bursts(&mut self) -> &mut VecDeque<SyntheticRateLimitBurst>;
    fn refuse(&mut self, burst: SyntheticRateLimitBurst);
    fn is_open_or_active(&self) -> bool;
    fn is_entry_persistence_armed(&self) -> bool;
    fn has_in_flight_exit(&self) -> bool {
        false
    }
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)>;
    fn set_rotation_exit_override(&mut self, ov: Option<(f64, bool)>);
    fn cap_rotation_exits_emitted(&self) -> u64;
    fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<rotation::ReplayIncumbentState>;
    fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<same_kernel_portfolio::ReplayCompetitorState>;
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
    ) -> Result<()>;
    fn metrics(&self) -> Metrics;
    fn finish(
        self,
    ) -> Result<(
        BasisReplayReport,
        same_kernel_portfolio::PortfolioSymbolFinishStats,
    )>;
}

impl<'a> PortfolioKernel<'a> for same_kernel::SameKernelSession<'a> {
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
        }) || self
            .st
            .resting_leg1
            .iter()
            .any(|r| matches!(r.order.kind, SameKernelOrderKind::Leg1 { is_entry: false }))
    }
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.delayed_books_at(at)
    }
    fn set_rotation_exit_override(&mut self, ov: Option<(f64, bool)>) {
        self.pending_rotation_exit_override = ov;
    }
    fn cap_rotation_exits_emitted(&self) -> u64 {
        self.engine.core().counters.cap_rotation_exits_emitted
    }
    fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<rotation::ReplayIncumbentState> {
        same_kernel::SameKernelSession::open_incumbent_snapshot(self, now_ms, vis_p, vis_h, regime)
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
    fn metrics(&self) -> Metrics {
        let (reserved_primary, reserved_hedge) = self.current_reserved_notional_by_leg();
        let (equity_primary, equity_hedge) = self.current_mid_equity_delta_by_leg();
        Metrics {
            gross: self.current_gross_notional_usd(),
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

pub(super) fn run<'a, K: PortfolioKernel<'a>>(
    manifest: &PortfolioReplayManifest,
    configs: &'a [BasisReplayConfig],
    streams: &mut [BasisTapeStream],
) -> Result<PortfolioBasisReplayReport> {
    let shared_hedge_budget = manifest
        .shared_hedge_budget
        .map(|b| ReplayLegBudget::from_config(b).map(|rb| Rc::new(RefCell::new(rb))))
        .transpose()?;
    let n = manifest.entries.len();
    let mut sessions = Vec::with_capacity(n);
    for (sym_idx, cfg) in configs.iter().enumerate() {
        sessions.push(K::open(cfg, shared_hedge_budget.clone(), sym_idx)?);
    }

    let mut current_frames: Vec<Option<BasisReplayFrame>> = Vec::with_capacity(n);
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(n);
    for (idx, stream) in streams.iter_mut().enumerate() {
        let first = stream.next_frame()?;
        if let Some(ref f) = first {
            heap.push(Reverse((f.now_ms, idx)));
        }
        current_frames.push(first);
    }

    let mut scheduled = Vec::new();
    let first_ms = heap.peek().map(|Reverse((at, _))| *at);
    if let Some(first_ms) = first_ms {
        for burst in &manifest.synthetic_rate_limit_bursts {
            scheduled.push(scheduled_refusal(*burst, None, first_ms));
        }
        for (symbol, session) in sessions.iter_mut().enumerate() {
            let symbol_first_ms = current_frames[symbol].as_ref().map(|first| first.now_ms);
            for burst in session.bursts().drain(..) {
                if let Some(anchor_ms) = symbol_first_ms {
                    scheduled.push(scheduled_refusal(burst, Some(symbol), anchor_ms));
                } else if burst.trigger_at_ms > 0
                    || (burst.leg == PairedLeg::Hedge && shared_hedge_budget.is_some())
                {
                    scheduled.push(scheduled_refusal(burst, Some(symbol), first_ms));
                }
            }
        }
    } else {
        for session in &mut sessions {
            session.bursts().clear();
        }
    }
    scheduled.sort_by_key(|(burst, _)| burst.trigger_at_ms);
    let mut scheduled = scheduled.into_iter().peekable();
    let mut sym_gross = vec![0.0_f64; n];
    let mut sym_reserved_gross = vec![0.0_f64; n];
    let mut sym_reserved_primary = vec![0.0_f64; n];
    let mut sym_reserved_hedge = vec![0.0_f64; n];
    let mut sym_entry_reserved_gross = vec![0.0_f64; n];
    let mut sym_eq_delta_primary = vec![0.0_f64; n];
    let mut sym_eq_delta_hedge = vec![0.0_f64; n];
    let mut portfolio_gross = 0.0_f64;
    let mut portfolio_reserved_gross = 0.0_f64;
    let mut portfolio_entry_reserved_gross = 0.0_f64;
    let mut peak_portfolio_gross_notional_usd = 0.0_f64;
    let mut peak_portfolio_reserved_gross_notional_usd = 0.0_f64;
    let mut peak_portfolio_entry_reserved_gross_notional_usd = 0.0_f64;
    let mut mtm_drift_above_cap_events = 0_u64;
    let mut portfolio_equity_delta = 0.0_f64;
    let mut peak_portfolio_equity_delta = 0.0_f64;
    let mut max_portfolio_drawdown_usd = 0.0_f64;
    let mut sym_off_hours: Vec<bool> = vec![false; n];
    let mut sym_last_regime: Vec<Option<SessionRegime>> = vec![None; n];
    let mut observed_fx: Vec<Option<crate::strategy::pair_basis::FxQuote>> = vec![None; n];
    let mut observed_funding_clock: Vec<Option<crate::strategy::basis_core::FundingClockSample>> =
        vec![None; n];
    let mut observed_primary_lease_ok: Vec<bool> = vec![true; n];
    let mut observed_reference_oracle_px: Vec<Option<Decimal>> = vec![None; n];
    let mut allocator_state = manifest
        .track02_allocator
        .map(|cfg| (cfg, vec![None::<(NormalizedLegBook, NormalizedLegBook)>; n]));
    let flat_mode = manifest.flat_ranking_mode;
    let cap_rot = manifest.cap_rotation;
    let track_batch_books = flat_mode.is_some() || cap_rot.enabled;
    let mut flat_observed_books: Vec<Option<(NormalizedLegBook, NormalizedLegBook)>> =
        if track_batch_books {
            vec![None; n]
        } else {
            Vec::new()
        };
    let mut batch_stepped: Vec<bool> = if flat_mode.is_some() {
        vec![false; n]
    } else {
        Vec::new()
    };
    let mut sym_last_declined_books: Vec<Option<(u64, u64)>> =
        if track_batch_books || allocator_state.is_some() {
            vec![None; n]
        } else {
            Vec::new()
        };
    let mut last_rotation_ms: Option<u64> = None;
    let mut sym_rotation_reentry_until_ms: Vec<u64> = vec![0; n];
    let mut active_rotation_challenger: Option<(usize, usize, u64)> = None;
    let venue_caps_rt = venue_caps::VenueCapsRuntime::new(manifest, configs);
    let mut min_venue_equity_usd = venue_caps_rt.as_ref().map_or_else(
        BTreeMap::new,
        venue_caps::VenueCapsRuntime::initial_dynamic_venue_equity,
    );
    let sym_imrs: Vec<f64> = manifest
        .entries
        .iter()
        .map(|e| e.base_imr_fraction.unwrap_or(0.20))
        .collect();
    let total_capital_usd: f64 = configs.iter().map(|c| c.initial_capital_usd).sum();
    let allocator_blocked_entries = Cell::new(0_u64);
    let flat_ranking_blocked_entries = Cell::new(0_u64);
    let venue_cap_blocked_entries = Cell::new(0_u64);
    let mut batch: Vec<(usize, BasisReplayFrame)> = Vec::new();

    while let Some(Reverse((batch_ms, first_idx))) = heap.pop() {
        batch.clear();
        batch.push((
            first_idx,
            current_frames[first_idx]
                .take()
                .expect("heap entry implies frame present"),
        ));
        if track_batch_books {
            while let Some(&Reverse((ts, _))) = heap.peek() {
                if ts != batch_ms {
                    break;
                }
                let Reverse((_, idx)) = heap.pop().expect("peeked");
                batch.push((
                    idx,
                    current_frames[idx]
                        .take()
                        .expect("heap entry implies frame present"),
                ));
            }
        }

        let eff_regime_for = |i: usize, last_reg: Option<SessionRegime>| {
            if configs[i].use_dynamic_session_regime {
                session_regime_at(batch_ms)
            } else {
                last_reg.unwrap_or(configs[i].tape_session_regime)
            }
        };

        for &(sym_idx, ref frame) in &batch {
            sym_last_regime[sym_idx] = Some(frame.regime);
            observed_fx[sym_idx] = frame.fx_quote;
            observed_funding_clock[sym_idx] = frame.funding_clock;
            observed_primary_lease_ok[sym_idx] = frame.primary_lease_ok;
            observed_reference_oracle_px[sym_idx] = frame.reference_oracle_px;
            sym_off_hours[sym_idx] =
                eff_regime_for(sym_idx, sym_last_regime[sym_idx]) != SessionRegime::UsRth;
        }
        if allocator_state.is_some() || track_batch_books || venue_caps_rt.is_some() {
            for i in 0..n {
                sym_off_hours[i] = eff_regime_for(i, sym_last_regime[i]) != SessionRegime::UsRth;
            }
        }

        // A shared account can be refused on a quiet symbol before another
        // symbol's next entry. Apply each event once, ordered ahead of same-time decisions.
        while let Some((burst, symbol)) =
            scheduled.next_if(|(burst, _)| burst.trigger_at_ms <= batch_ms)
        {
            if let Some(symbol) = symbol {
                sessions[symbol].refuse(burst);
            } else if let Some(pool) = shared_hedge_budget
                .as_ref()
                .filter(|_| burst.leg == PairedLeg::Hedge)
            {
                pool.borrow_mut()
                    .record_rate_limit_with_retry(burst.trigger_at_ms, burst.retry_after_ms);
            } else {
                for session in &mut sessions {
                    session.refuse(burst);
                }
            }
        }

        if let Some((_, chal_i, until_ms)) = active_rotation_challenger
            && (batch_ms >= until_ms || sessions[chal_i].is_open_or_active())
        {
            active_rotation_challenger = None;
        }
        let batch_active_chal = active_rotation_challenger.map(|(_, c, _)| c);

        if track_batch_books {
            if flat_mode.is_some() {
                batch_stepped.fill(false);
            }
            for (i, sess) in sessions.iter_mut().enumerate() {
                if let Some(vis) = sess.visible_books(batch_ms) {
                    flat_observed_books[i] = Some(vis);
                }
            }
            for &(sym_idx, ref frame) in &batch {
                if let Some(vis) = flat_ranking::causal_batch_visible_books(
                    &configs[sym_idx],
                    frame,
                    flat_observed_books[sym_idx].clone(),
                ) {
                    flat_observed_books[sym_idx] = Some(vis);
                }
            }
            if let Some((_, alloc_books)) = &mut allocator_state {
                alloc_books.clone_from(&flat_observed_books);
            }
            if let Some(mode) = flat_mode {
                if batch.len() > 1 {
                    let vc = venue_caps_rt.as_ref().map(|rt| {
                        rt.view(
                            &sym_reserved_primary,
                            &sym_reserved_hedge,
                            &sym_eq_delta_primary,
                            &sym_eq_delta_hedge,
                            &sym_off_hours,
                        )
                    });
                    flat_ranking::sort_batch_tail(
                        &mut batch,
                        &sessions,
                        manifest,
                        configs,
                        batch_ms,
                        &sym_reserved_gross,
                        &sym_off_hours,
                        &sym_last_regime,
                        &flat_observed_books,
                        &observed_fx,
                        &observed_funding_clock,
                        &observed_primary_lease_ok,
                        &observed_reference_oracle_px,
                        &sym_rotation_reentry_until_ms,
                        batch_active_chal,
                        vc.as_ref(),
                        mode,
                    );
                }
            } else if batch.len() > 1 {
                rotation::sort_fifo_batch(&mut batch, &sessions, batch_active_chal);
            }
        }

        let batch_rot_plan = cap_rot
            .enabled
            .then(|| {
                let vc = venue_caps_rt.as_ref().map(|rt| {
                    rt.view(
                        &sym_reserved_primary,
                        &sym_reserved_hedge,
                        &sym_eq_delta_primary,
                        &sym_eq_delta_hedge,
                        &sym_off_hours,
                    )
                });
                rotation::select_replay_cap_rotation(
                    rotation::ReplayRotationInputs {
                        manifest,
                        configs,
                        batch_ms,
                        last_rotation_ms,
                        sym_rotation_reentry_until_ms: &sym_rotation_reentry_until_ms,
                        sym_reserved_gross: &sym_reserved_gross,
                        sym_off_hours: &sym_off_hours,
                        sym_imrs: &sym_imrs,
                        sym_last_regime: &sym_last_regime,
                        observed_books: &flat_observed_books,
                        sym_last_declined_books: &sym_last_declined_books,
                        observed_fx: &observed_fx,
                        observed_funding_clock: &observed_funding_clock,
                        observed_primary_lease_ok: &observed_primary_lease_ok,
                        observed_reference_oracle_px: &observed_reference_oracle_px,
                        vc_view: vc.as_ref(),
                        total_capital_usd,
                    },
                    &sessions,
                    &batch,
                )
            })
            .flatten();

        while let Some((sym_idx, frame)) = batch.pop() {
            if !track_batch_books && let Some((_, observed_books)) = &mut allocator_state {
                for (i, sess) in sessions.iter_mut().enumerate() {
                    if i == sym_idx {
                        continue;
                    }
                    if let Some((vp, vh)) = sess.visible_books(frame.now_ms) {
                        observed_books[i] = Some((vp, vh));
                    }
                }
            }
            let active_chal = active_rotation_challenger.and_then(|(_, c, u)| {
                (frame.now_ms < u && !sessions[c].is_open_or_active()).then_some(c)
            });

            let quota_util_pct = if manifest.quota_priority.is_some() {
                shared_hedge_budget
                    .as_ref()
                    .map_or(0.0, |sb| sb.borrow_mut().utilization_pct(frame.now_ms))
            } else {
                0.0
            };

            let competitor_states: Vec<Option<same_kernel_portfolio::ReplayCompetitorState>> =
                if let Some((_, observed_books)) = &allocator_state {
                    sessions
                        .iter()
                        .enumerate()
                        .map(|(i, sess)| {
                            if i == sym_idx {
                                return None;
                            }
                            let (vp, vh) = observed_books[i].as_ref()?;
                            sess.competitor_state(
                                frame.now_ms,
                                vp,
                                vh,
                                eff_regime_for(i, sym_last_regime[i]),
                            )
                        })
                        .collect()
                } else if flat_mode.is_some() {
                    sessions
                        .iter()
                        .enumerate()
                        .map(|(i, sess)| {
                            if i == sym_idx || batch_stepped[i] {
                                return None;
                            }
                            let (vp, vh) = flat_observed_books[i].as_ref()?;
                            sess.competitor_state(
                                frame.now_ms,
                                vp,
                                vh,
                                eff_regime_for(i, sym_last_regime[i]),
                            )
                        })
                        .collect()
                } else {
                    rotation::build_fifo_challenger_competitors(
                        &sessions,
                        &flat_observed_books,
                        &sym_last_regime,
                        eff_regime_for,
                        frame.now_ms,
                        sym_idx,
                        active_chal,
                    )
                };

            let pre_step_eligible = if track_batch_books {
                flat_observed_books[sym_idx]
                    .as_ref()
                    .and_then(|(vp, vh)| {
                        sessions[sym_idx].competitor_state(
                            frame.now_ms,
                            vp,
                            vh,
                            eff_regime_for(sym_idx, sym_last_regime[sym_idx]),
                        )
                    })
                    .is_some()
            } else if let Some((_, observed_books)) = &mut allocator_state {
                if (configs[sym_idx].execution_latency.primary_feed_delay_ms > 0
                    || configs[sym_idx].execution_latency.hedge_feed_delay_ms > 0)
                    && let Some(vis) = sessions[sym_idx].visible_books(frame.now_ms)
                {
                    observed_books[sym_idx] = Some(vis);
                }
                flat_ranking::causal_batch_visible_books(
                    &configs[sym_idx],
                    &frame,
                    observed_books[sym_idx].clone(),
                )
                .and_then(|(vp, vh)| {
                    sessions[sym_idx].competitor_state(
                        frame.now_ms,
                        &vp,
                        &vh,
                        eff_regime_for(sym_idx, sym_last_regime[sym_idx]),
                    )
                })
                .is_some()
            } else {
                false
            };

            let gate_blocked = Cell::new(false);
            let venue_caps_view = venue_caps_rt.as_ref().map(|rt| {
                rt.view(
                    &sym_reserved_primary,
                    &sym_reserved_hedge,
                    &sym_eq_delta_primary,
                    &sym_eq_delta_hedge,
                    &sym_off_hours,
                )
            });
            let gate_ctx = same_kernel_portfolio::PortfolioGateContext {
                manifest,
                configs,
                sym_idx,
                frame: &frame,
                has_shared_budget: shared_hedge_budget.is_some(),
                quota_util_pct,
                sym_reserved_gross: &sym_reserved_gross,
                sym_off_hours: &sym_off_hours,
                sym_imrs: &sym_imrs,
                total_capital_usd,
                allocator_state: &allocator_state,
                observed_books: &flat_observed_books,
                batch_stepped: &batch_stepped,
                sym_last_declined_books: &sym_last_declined_books,
                sym_rotation_reentry_until_ms: &sym_rotation_reentry_until_ms,
                active_rotation_challenger: active_chal,
                competitor_states: &competitor_states,
                observed_fx: &observed_fx,
                observed_funding_clock: &observed_funding_clock,
                observed_primary_lease_ok: &observed_primary_lease_ok,
                observed_reference_oracle_px: &observed_reference_oracle_px,
                allocator_blocked_entries: &allocator_blocked_entries,
                flat_ranking_blocked_entries: &flat_ranking_blocked_entries,
                venue_caps: venue_caps_view,
                venue_cap_blocked_entries: &venue_cap_blocked_entries,
            };
            let rot_ov = batch_rot_plan
                .filter(|d| d.incumbent_slot_idx == sym_idx)
                .map(|d| (d.target_exit_bp, d.force_ioc));
            let before_rot_emitted = sessions[sym_idx].cap_rotation_exits_emitted();
            let prev_gross = sym_gross[sym_idx];
            sessions[sym_idx].set_rotation_exit_override(rot_ov);
            let adv_res = sessions[sym_idx].advance(&frame, &|cand| {
                let d = same_kernel_portfolio::evaluate_portfolio_entry_gate(&gate_ctx, cand);
                if d == PortfolioEntryGateDecision::Block {
                    gate_blocked.set(true);
                }
                d
            });
            sessions[sym_idx].set_rotation_exit_override(None);
            adv_res?;

            let m = sessions[sym_idx].metrics();
            let rot_dispatched = if let Some(dec) =
                batch_rot_plan.filter(|d| d.incumbent_slot_idx == sym_idx)
                && sessions[sym_idx].cap_rotation_exits_emitted() > before_rot_emitted
                && (m.gross + 1e-6 < prev_gross || sessions[sym_idx].has_in_flight_exit())
            {
                let until = frame.now_ms.saturating_add(cap_rot.cooldown_ms);
                last_rotation_ms = Some(frame.now_ms);
                sym_rotation_reentry_until_ms[sym_idx] =
                    sym_rotation_reentry_until_ms[sym_idx].max(until);
                active_rotation_challenger = Some((sym_idx, dec.challenger_slot_idx, until));
                true
            } else {
                false
            };
            if let Some((inc_i, chal_i, _)) = active_rotation_challenger
                && sym_idx == chal_i
                && !sessions[inc_i].is_open_or_active()
            {
                active_rotation_challenger = None;
            }
            let prev_res_p = sym_reserved_primary[sym_idx];
            let prev_res_h = sym_reserved_hedge[sym_idx];
            let prev_eq_p = sym_eq_delta_primary[sym_idx];
            let prev_eq_h = sym_eq_delta_hedge[sym_idx];
            let new_reserved = m.reserved_primary + m.reserved_hedge;
            sym_reserved_primary[sym_idx] = m.reserved_primary;
            sym_reserved_hedge[sym_idx] = m.reserved_hedge;
            portfolio_gross = (portfolio_gross - sym_gross[sym_idx] + m.gross).max(0.0);
            sym_gross[sym_idx] = m.gross;
            peak_portfolio_gross_notional_usd =
                peak_portfolio_gross_notional_usd.max(portfolio_gross);

            portfolio_reserved_gross =
                (portfolio_reserved_gross - sym_reserved_gross[sym_idx] + new_reserved).max(0.0);
            sym_reserved_gross[sym_idx] = new_reserved;
            peak_portfolio_reserved_gross_notional_usd =
                peak_portfolio_reserved_gross_notional_usd.max(portfolio_reserved_gross);

            portfolio_entry_reserved_gross = (portfolio_entry_reserved_gross
                - sym_entry_reserved_gross[sym_idx]
                + m.entry_reserved)
                .max(0.0);
            sym_entry_reserved_gross[sym_idx] = m.entry_reserved;
            peak_portfolio_entry_reserved_gross_notional_usd =
                peak_portfolio_entry_reserved_gross_notional_usd
                    .max(portfolio_entry_reserved_gross);
            if let Some(cap) = manifest.portfolio_max_gross_notional_usd
                && (portfolio_gross > cap + 1e-9 || portfolio_reserved_gross > cap + 1e-9)
                && portfolio_entry_reserved_gross <= cap + 0.01
            {
                mtm_drift_above_cap_events += 1;
            }

            let prev_eq = prev_eq_p + prev_eq_h;
            sym_eq_delta_primary[sym_idx] = m.equity_primary;
            sym_eq_delta_hedge[sym_idx] = m.equity_hedge;
            portfolio_equity_delta += (m.equity_primary + m.equity_hedge) - prev_eq;
            peak_portfolio_equity_delta = peak_portfolio_equity_delta.max(portfolio_equity_delta);
            max_portfolio_drawdown_usd = max_portfolio_drawdown_usd
                .max(peak_portfolio_equity_delta - portfolio_equity_delta);
            if let Some(rt) = &venue_caps_rt {
                rt.update_min_venue_equity(
                    sym_idx,
                    &sym_eq_delta_primary,
                    &sym_eq_delta_hedge,
                    &mut min_venue_equity_usd,
                );
            }

            if track_batch_books {
                if flat_mode.is_some() {
                    batch_stepped[sym_idx] = true;
                }
                flat_observed_books[sym_idx] = sessions[sym_idx].visible_books(frame.now_ms);
                if let Some((_, observed_books)) = &mut allocator_state {
                    observed_books[sym_idx] = flat_observed_books[sym_idx].clone();
                }
                sym_last_declined_books[sym_idx] = if pre_step_eligible
                    && !gate_blocked.get()
                    && !sessions[sym_idx].is_entry_persistence_armed()
                    && !sessions[sym_idx].is_open_or_active()
                    && m.gross == 0.0
                    && new_reserved == 0.0
                {
                    flat_observed_books[sym_idx]
                        .as_ref()
                        .map(|(vp, vh)| (vp.receipt_ms, vh.receipt_ms))
                } else {
                    None
                };
                let cur_chal = active_rotation_challenger.and_then(|(_, c, u)| {
                    (batch_ms < u && !sessions[c].is_open_or_active()).then_some(c)
                });
                if let Some(mode) = flat_mode {
                    let changed = rot_dispatched
                        || (m.reserved_primary - prev_res_p).abs() > 1e-6
                        || (m.reserved_hedge - prev_res_h).abs() > 1e-6
                        || (m.equity_primary - prev_eq_p).abs() > 1e-6
                        || (m.equity_hedge - prev_eq_h).abs() > 1e-6;
                    if batch.len() > 1 && changed {
                        let vc = venue_caps_rt.as_ref().map(|rt| {
                            rt.view(
                                &sym_reserved_primary,
                                &sym_reserved_hedge,
                                &sym_eq_delta_primary,
                                &sym_eq_delta_hedge,
                                &sym_off_hours,
                            )
                        });
                        flat_ranking::sort_batch_tail(
                            &mut batch,
                            &sessions,
                            manifest,
                            configs,
                            batch_ms,
                            &sym_reserved_gross,
                            &sym_off_hours,
                            &sym_last_regime,
                            &flat_observed_books,
                            &observed_fx,
                            &observed_funding_clock,
                            &observed_primary_lease_ok,
                            &observed_reference_oracle_px,
                            &sym_rotation_reentry_until_ms,
                            cur_chal,
                            vc.as_ref(),
                            mode,
                        );
                    }
                } else if batch.len() > 1 && rot_dispatched {
                    rotation::sort_fifo_batch(&mut batch, &sessions, cur_chal);
                }
            } else if let Some((_, observed_books)) = &mut allocator_state {
                observed_books[sym_idx] = sessions[sym_idx].visible_books(frame.now_ms);
                sym_last_declined_books[sym_idx] = if pre_step_eligible
                    && !gate_blocked.get()
                    && !sessions[sym_idx].is_entry_persistence_armed()
                    && !sessions[sym_idx].is_open_or_active()
                    && m.gross == 0.0
                    && new_reserved == 0.0
                {
                    observed_books[sym_idx]
                        .as_ref()
                        .map(|(vp, vh)| (vp.receipt_ms, vh.receipt_ms))
                } else {
                    None
                };
            }

            if let Some(next_f) = streams[sym_idx].next_frame()? {
                heap.push(Reverse((next_f.now_ms, sym_idx)));
                current_frames[sym_idx] = Some(next_f);
            }
        }
    }

    let mut reports_and_stats = Vec::with_capacity(n);
    for session in sessions {
        reports_and_stats.push(session.finish()?);
    }
    let terminal_venue_equity_usd = venue_caps_rt.as_ref().map_or_else(BTreeMap::new, |rt| {
        rt.terminal_dynamic_venue_equity(&sym_eq_delta_primary, &sym_eq_delta_hedge)
    });
    Ok(same_kernel_portfolio::finalize_portfolio_report(
        manifest,
        reports_and_stats,
        peak_portfolio_gross_notional_usd,
        peak_portfolio_reserved_gross_notional_usd,
        peak_portfolio_entry_reserved_gross_notional_usd,
        mtm_drift_above_cap_events,
        max_portfolio_drawdown_usd,
        allocator_blocked_entries.get(),
        flat_ranking_blocked_entries.get(),
        venue_cap_blocked_entries.get(),
        min_venue_equity_usd,
        terminal_venue_equity_usd,
    ))
}

#[cfg(test)]
#[path = "basis_replay_portfolio_burst_tests.rs"]
mod tests;
