//! Chronological portfolio clock, venue budgets and capital shared by both replay engines.

use super::*;
use crate::strategy::sequential_basis::PortfolioEntryGateDecision;

pub(super) struct Metrics {
    gross: f64,
    reserved_primary: f64,
    reserved_hedge: f64,
    entry_reserved: f64,
    equity_primary: f64,
    equity_hedge: f64,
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
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)>;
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

impl<'a> PortfolioKernel<'a> for ReplaySession<'a> {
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
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.delayed_books_at(at)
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
        self.finalize()
    }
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
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.delayed_books_at(at)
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
    let mut allocator_state = manifest
        .track02_allocator
        .map(|cfg| (cfg, vec![None::<(NormalizedLegBook, NormalizedLegBook)>; n]));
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
    let venue_cap_blocked_entries = Cell::new(0_u64);

    while let Some(Reverse((_, sym_idx))) = heap.pop() {
        let frame = current_frames[sym_idx]
            .take()
            .expect("heap entry implies frame present");
        sym_last_regime[sym_idx] = Some(frame.regime);
        observed_fx[sym_idx] = frame.fx_quote;
        observed_funding_clock[sym_idx] = frame.funding_clock;
        let eff_regime_for = |i: usize, last_reg: Option<SessionRegime>| {
            if configs[i].use_dynamic_session_regime {
                session_regime_at(frame.now_ms)
            } else {
                last_reg.unwrap_or(configs[i].tape_session_regime)
            }
        };
        sym_off_hours[sym_idx] =
            eff_regime_for(sym_idx, sym_last_regime[sym_idx]) != SessionRegime::UsRth;
        if allocator_state.is_some() || venue_caps_rt.is_some() {
            for i in 0..n {
                if i != sym_idx {
                    sym_off_hours[i] =
                        eff_regime_for(i, sym_last_regime[i]) != SessionRegime::UsRth;
                }
            }
        }
        if let Some((_, observed_books)) = &mut allocator_state {
            for (i, sess) in sessions.iter_mut().enumerate() {
                if i == sym_idx {
                    continue;
                }
                if let Some((vp, vh)) = sess.visible_books(frame.now_ms) {
                    observed_books[i] = Some((vp, vh));
                }
            }
        }

        // A shared account can be refused on a quiet symbol before another
        // symbol's next entry. Apply each event once, ordered ahead of same-time decisions.
        while let Some((burst, symbol)) =
            scheduled.next_if(|(burst, _)| burst.trigger_at_ms <= frame.now_ms)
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
            } else {
                Vec::new()
            };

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
            competitor_states: &competitor_states,
            observed_fx: &observed_fx,
            observed_funding_clock: &observed_funding_clock,
            allocator_blocked_entries: &allocator_blocked_entries,
            venue_caps: venue_caps_view,
            venue_cap_blocked_entries: &venue_cap_blocked_entries,
        };
        sessions[sym_idx].advance(&frame, &|cand| {
            same_kernel_portfolio::evaluate_portfolio_entry_gate(&gate_ctx, cand)
        })?;

        let m = sessions[sym_idx].metrics();
        let new_reserved = m.reserved_primary + m.reserved_hedge;
        sym_reserved_primary[sym_idx] = m.reserved_primary;
        sym_reserved_hedge[sym_idx] = m.reserved_hedge;
        portfolio_gross = (portfolio_gross - sym_gross[sym_idx] + m.gross).max(0.0);
        sym_gross[sym_idx] = m.gross;
        peak_portfolio_gross_notional_usd = peak_portfolio_gross_notional_usd.max(portfolio_gross);

        portfolio_reserved_gross =
            (portfolio_reserved_gross - sym_reserved_gross[sym_idx] + new_reserved).max(0.0);
        sym_reserved_gross[sym_idx] = new_reserved;
        peak_portfolio_reserved_gross_notional_usd =
            peak_portfolio_reserved_gross_notional_usd.max(portfolio_reserved_gross);

        portfolio_entry_reserved_gross =
            (portfolio_entry_reserved_gross - sym_entry_reserved_gross[sym_idx] + m.entry_reserved)
                .max(0.0);
        sym_entry_reserved_gross[sym_idx] = m.entry_reserved;
        peak_portfolio_entry_reserved_gross_notional_usd =
            peak_portfolio_entry_reserved_gross_notional_usd.max(portfolio_entry_reserved_gross);
        if let Some(cap) = manifest.portfolio_max_gross_notional_usd
            && (portfolio_gross > cap + 1e-9 || portfolio_reserved_gross > cap + 1e-9)
            && portfolio_entry_reserved_gross <= cap + 0.01
        {
            mtm_drift_above_cap_events += 1;
        }

        let prev_eq = sym_eq_delta_primary[sym_idx] + sym_eq_delta_hedge[sym_idx];
        sym_eq_delta_primary[sym_idx] = m.equity_primary;
        sym_eq_delta_hedge[sym_idx] = m.equity_hedge;
        portfolio_equity_delta += (m.equity_primary + m.equity_hedge) - prev_eq;
        peak_portfolio_equity_delta = peak_portfolio_equity_delta.max(portfolio_equity_delta);
        max_portfolio_drawdown_usd =
            max_portfolio_drawdown_usd.max(peak_portfolio_equity_delta - portfolio_equity_delta);
        if let Some(rt) = &venue_caps_rt {
            rt.update_min_venue_equity(
                sym_idx,
                &sym_eq_delta_primary,
                &sym_eq_delta_hedge,
                &mut min_venue_equity_usd,
            );
        }

        if let Some((_, observed_books)) = &mut allocator_state {
            observed_books[sym_idx] = sessions[sym_idx].visible_books(frame.now_ms);
        }
        if let Some(next_f) = streams[sym_idx].next_frame()? {
            heap.push(Reverse((next_f.now_ms, sym_idx)));
            current_frames[sym_idx] = Some(next_f);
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
        venue_cap_blocked_entries.get(),
        min_venue_equity_usd,
        terminal_venue_equity_usd,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_budget::OrderBudgetConfig;

    struct EmptyTolerantKernel<'a, K> {
        inner: K,
        cfg: &'a BasisReplayConfig,
        saw_frames: bool,
    }

    impl<'a, K: PortfolioKernel<'a>> PortfolioKernel<'a> for EmptyTolerantKernel<'a, K> {
        fn open(
            cfg: &'a BasisReplayConfig,
            shared: Option<SharedBudgetHandle>,
            index: usize,
        ) -> Result<Self> {
            Ok(Self {
                inner: K::open(cfg, shared, index)?,
                cfg,
                saw_frames: false,
            })
        }
        fn bursts(&mut self) -> &mut VecDeque<SyntheticRateLimitBurst> {
            self.inner.bursts()
        }
        fn refuse(&mut self, burst: SyntheticRateLimitBurst) {
            self.inner.refuse(burst);
        }
        fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
            self.inner.visible_books(at)
        }
        fn competitor_state(
            &self,
            now_ms: u64,
            vis_p: &NormalizedLegBook,
            vis_h: &NormalizedLegBook,
            regime: SessionRegime,
        ) -> Option<same_kernel_portfolio::ReplayCompetitorState> {
            self.inner.competitor_state(now_ms, vis_p, vis_h, regime)
        }
        fn advance(
            &mut self,
            frame: &BasisReplayFrame,
            gate: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
        ) -> Result<()> {
            self.saw_frames = true;
            self.inner.advance(frame, gate)
        }
        fn metrics(&self) -> Metrics {
            self.inner.metrics()
        }
        fn finish(
            self,
        ) -> Result<(
            BasisReplayReport,
            same_kernel_portfolio::PortfolioSymbolFinishStats,
        )> {
            if self.saw_frames {
                self.inner.finish()
            } else {
                let dummy = flat_frame(self.cfg.window.warmup_start_ms);
                let rep = run_continuous_basis_replay(self.cfg, &[dummy])?;
                Ok((
                    rep,
                    same_kernel_portfolio::PortfolioSymbolFinishStats::default(),
                ))
            }
        }
    }

    fn dec(s: &str) -> Decimal {
        s.parse().expect("valid decimal")
    }

    fn book(now_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
        NormalizedLegBook {
            source_ms: now_ms,
            receipt_ms: now_ms,
            bid_px: dec(bid.0),
            bid_sz: dec(bid.1),
            ask_px: dec(ask.0),
            ask_sz: dec(ask.1),
            bids: vec![(dec(bid.0), dec(bid.1))],
            asks: vec![(dec(ask.0), dec(ask.1))],
        }
    }

    fn mk_frame(
        now_ms: u64,
        p_bid: (&str, &str),
        p_ask: (&str, &str),
        h_bid: (&str, &str),
        h_ask: (&str, &str),
    ) -> BasisReplayFrame {
        BasisReplayFrame {
            now_ms,
            primary: book(now_ms, p_bid, p_ask),
            hedge: book(now_ms, h_bid, h_ask),
            reference_oracle_px: Some(dec("100.05")),
            regime: session_regime_at(now_ms),
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        }
    }

    fn flat_frame(at: u64) -> BasisReplayFrame {
        mk_frame(
            at,
            ("99.99", "2"),
            ("100", "2"),
            ("100", "2"),
            ("100.01", "2"),
        )
    }

    fn entry_frame(at: u64) -> BasisReplayFrame {
        mk_frame(
            at,
            ("99.98", "2"),
            ("100", "2"),
            ("100.14", "2"),
            ("100.16", "2"),
        )
    }

    fn exit_frame(at: u64) -> BasisReplayFrame {
        mk_frame(
            at,
            ("100.05", "2"),
            ("100.07", "2"),
            ("100", "2"),
            ("100.02", "2"),
        )
    }

    fn test_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
        BasisReplayConfig {
            core: BasisCoreConfig {
                primary_venue_id: "entropy".into(),
                hedge_venue_id: "lighter".into(),
                entry_bp: 6.0,
                exit_bp: 0.0,
                max_entry_bp: 45.0,
                persist_ms: 0,
                post_trade_refresh_lock: false,
                clip_usd: 80.0,
                max_notional_usd: 160.0,
                max_order_usd: 80.0,
                max_total_notional_usd: 160.0,
                ladder_floor_frac: 0.25,
                ladder_scale_bps: 0.0,
                ladder_convex_power: 1.0,
                max_hold_ms: 86_400_000,
                max_primary_book_age_ms: 5_000,
                max_hedge_book_age_ms: 5_000,
                max_venue_clock_skew_ms: 5_000,
                slippage_bps: 15.0,
                max_oracle_divergence_bps: 60.0,
                require_reference_oracle_for_entry: false,
                residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
                adl_delta_breaker: AdlDeltaBreakerConfig::default(),
                kalman_basis: None,
                funding_settlement: Default::default(),
                multi_oracle: None,
                latency_budget: Default::default(),
                spread_cost_entry_coeff: 0.0,
                primary_entry_fee_bps: 0.90,
                primary_exit_fee_bps: 0.90,
                hedge_entry_fee_bps: 0.0,
                hedge_exit_fee_bps: 0.0,
                fee_rebate_bps: 0.0,
                take_fraction: 1.0,
                session_bands: None,
                toxicity_guard: Default::default(),
            },
            constraints: BasisLegConstraints::default(),
            window,
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 0.90,
            hedge_taker_fee_bps: 0.0,
            primary_maker_fee_bps: None,
            tape_session_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: true,
            execution_latency: ReplayExecutionLatencyConfig {
                execution_mode: ReplayExecutionMode::SequentialBounded,
                sequential_first_leg: PairedLeg::Primary,
                enforce_roundtrip_fee_gate: true,
                drain_flatten_positions: true,
                ..ReplayExecutionLatencyConfig::default()
            },
            track02_extensions: None,
            slow_band: None,
            cross_stablecoin_fx: None,
        }
    }

    #[test]
    fn empty_stream_symbol_shared_hedge_burst_blocks_sibling_in_both_kernels() {
        let window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 2_000,
            eval_end_ms: 10_000,
            drain_end_ms: 11_000,
        };
        let frames_b = vec![
            flat_frame(1_000),
            entry_frame(3_200),
            flat_frame(3_210),
            exit_frame(3_400),
            flat_frame(3_410),
            entry_frame(4_000),
            flat_frame(4_010),
            exit_frame(4_200),
            flat_frame(4_210),
            flat_frame(10_000),
            flat_frame(11_000),
        ];
        for (label, trigger_at_ms, retry_after_ms) in [
            ("explicit trigger_at_ms > 0", 3_000_u64, Some(1_000_u64)),
            ("anchored trigger_at_ms == 0", 0_u64, Some(3_000_u64)),
        ] {
            let mut configs = vec![test_cfg(window); 2];
            configs[0]
                .execution_latency
                .synthetic_rate_limit_bursts
                .push(SyntheticRateLimitBurst {
                    trigger_at_ms,
                    leg: PairedLeg::Hedge,
                    retry_after_ms,
                });
            let manifest = PortfolioReplayManifest {
                entries: ["A", "B"]
                    .map(|symbol| PortfolioSymbolSpec {
                        symbol: symbol.into(),
                        venue_pair: "entropy-lighter".into(),
                        ..Default::default()
                    })
                    .into(),
                shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(
                    OrderBudgetConfig {
                        cooldown_ms_on_rate_limit: 100,
                        max_consecutive_rate_limits_before_halt: 2,
                        ..Default::default()
                    },
                )),
                ..Default::default()
            };
            let mut legacy_streams = vec![
                BasisTapeStream::VecFrames {
                    frames: Vec::new().into_iter(),
                },
                BasisTapeStream::VecFrames {
                    frames: frames_b.clone().into_iter(),
                },
            ];
            let mut same_streams = vec![
                BasisTapeStream::VecFrames {
                    frames: Vec::new().into_iter(),
                },
                BasisTapeStream::VecFrames {
                    frames: frames_b.clone().into_iter(),
                },
            ];
            let legacy =
                run::<EmptyTolerantKernel<ReplaySession>>(&manifest, &configs, &mut legacy_streams)
                    .expect("legacy");
            let same = run::<EmptyTolerantKernel<same_kernel::SameKernelSession>>(
                &manifest,
                &configs,
                &mut same_streams,
            )
            .expect("same-kernel");
            assert_eq!(
                legacy.symbols[1].report.rate_limit_blocked_entries, 1,
                "{label}: legacy sibling B must be blocked"
            );
            assert_eq!(
                same.symbols[1].report.rate_limit_blocked_entries, 1,
                "{label}: same-kernel sibling B must be blocked"
            );
            assert_eq!(
                legacy.symbols[1].report.entries_filled, 1,
                "{label}: legacy sibling B must recover at 4_000"
            );
            assert_eq!(
                same.symbols[1].report.entries_filled, 1,
                "{label}: same-kernel sibling B must recover at 4_000"
            );
            assert_eq!(
                same.symbols[1].report.exits_filled, legacy.symbols[1].report.exits_filled,
                "{label}"
            );
        }
    }

    #[test]
    fn same_kernel_trigger_rate_limit_skips_engine_budget_when_shared_hedge_budget_active() {
        let window = ReplayWindowSpec {
            warmup_start_ms: 1_000,
            eval_start_ms: 2_000,
            eval_end_ms: 70_000,
            drain_end_ms: 71_000,
        };
        let cfg = test_cfg(window);
        for (label, retry_after_ms, blocked_at, recovered_at) in [
            ("retry_after=Some(100)", Some(100_u64), 3_650_u64, 3_700_u64),
            ("retry_after=None", None, 63_599_u64, 63_600_u64),
        ] {
            let shared = Rc::new(RefCell::new(
                ReplayLegBudget::from_config(ReplayLegBudgetConfig::SlidingWindow(
                    OrderBudgetConfig {
                        cooldown_ms_on_rate_limit: 100,
                        max_consecutive_rate_limits_before_halt: 5,
                        ..Default::default()
                    },
                ))
                .expect("shared budget"),
            ));
            let mut session =
                same_kernel::SameKernelSession::new_with_budgets(&cfg, Some(shared.clone()), 0)
                    .expect("same-kernel session");
            // Trigger 4 refusals (exceeding engine's default 3-halt threshold, below shared's 5).
            for i in 0..4_u64 {
                session.trigger_rate_limit(SyntheticRateLimitBurst {
                    trigger_at_ms: 3_000 + i * 200,
                    leg: PairedLeg::Hedge,
                    retry_after_ms,
                });
            }
            assert!(
                !session.engine.budget().is_any_halted(),
                "{label}: internal engine budget must not be double-charged when shared_hedge_budget is active"
            );
            assert!(
                !session.admit_external_budget(blocked_at),
                "{label}: shared cooldown must block at {blocked_at}"
            );
            assert!(
                session.admit_external_budget(recovered_at),
                "{label}: shared cooldown must recover at {recovered_at}"
            );
        }
    }
}
