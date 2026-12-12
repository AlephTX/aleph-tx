//! Chronological portfolio clock, venue budgets and capital shared by both replay engines.

use super::*;

pub(super) struct Metrics {
    gross: f64,
    reserved: f64,
    entry_reserved: f64,
    equity: f64,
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
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate) -> bool,
    ) -> Result<()>;
    fn metrics(&self) -> Metrics;
    fn finish(self) -> Result<(BasisReplayReport, u64)>;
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
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate) -> bool,
    ) -> Result<()> {
        self.step_frame(frame, Some(gate))?;
        Ok(())
    }
    fn metrics(&self) -> Metrics {
        Metrics {
            gross: self.current_gross_notional_usd(),
            reserved: self.current_reserved_gross_notional_usd(),
            entry_reserved: self.current_entry_reserved_gross_notional_usd(),
            equity: self.current_mid_equity_delta_usd(),
        }
    }
    fn finish(self) -> Result<(BasisReplayReport, u64)> {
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
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate) -> bool,
    ) -> Result<()> {
        self.step_frame_with_gate(frame, Some(gate))
    }
    fn metrics(&self) -> Metrics {
        Metrics {
            gross: self.current_gross_notional_usd(),
            reserved: self.current_reserved_gross_notional_usd(),
            entry_reserved: self.current_entry_reserved_gross_notional_usd(),
            equity: self.current_mid_equity_delta_usd(),
        }
    }
    fn finish(self) -> Result<(BasisReplayReport, u64)> {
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
            if let Some(first) = current_frames[symbol].as_ref() {
                for burst in session.bursts().drain(..) {
                    scheduled.push(scheduled_refusal(burst, Some(symbol), first.now_ms));
                }
            }
        }
    }
    scheduled.sort_by_key(|(burst, _)| burst.trigger_at_ms);
    let mut scheduled = scheduled.into_iter().peekable();
    let mut sym_gross = vec![0.0_f64; n];
    let mut sym_reserved_gross = vec![0.0_f64; n];
    let mut sym_entry_reserved_gross = vec![0.0_f64; n];
    let mut sym_eq_delta = vec![0.0_f64; n];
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
    let mut sym_edges_bps: Vec<f64> = vec![0.0_f64; n];
    let mut sym_off_hours: Vec<bool> = vec![false; n];
    let mut allocator_state = manifest
        .track02_allocator
        .map(|cfg| (cfg, vec![None::<(NormalizedLegBook, NormalizedLegBook)>; n]));
    let sym_imrs: Vec<f64> = manifest
        .entries
        .iter()
        .map(|e| e.base_imr_fraction.unwrap_or(0.20))
        .collect();
    let total_capital_usd: f64 = configs.iter().map(|c| c.initial_capital_usd).sum();
    let allocator_blocked_entries = Cell::new(0_u64);

    while let Some(Reverse((_, sym_idx))) = heap.pop() {
        let frame = current_frames[sym_idx]
            .take()
            .expect("heap entry implies frame present");
        sym_off_hours[sym_idx] =
            same_kernel_helpers::session_is_off_hours_at(&configs[sym_idx], frame.now_ms);
        if let Some((_, observed_books)) = &mut allocator_state {
            for (i, sess) in sessions.iter_mut().enumerate() {
                if i == sym_idx {
                    continue;
                }
                sym_off_hours[i] =
                    same_kernel_helpers::session_is_off_hours_at(&configs[i], frame.now_ms);
                if let Some((vp, vh)) = sess.visible_books(frame.now_ms) {
                    sym_edges_bps[i] =
                        same_kernel_helpers::compute_visible_pair_edge_bps(&configs[i], &vp, &vh);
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

        let gate_ctx = same_kernel_portfolio::PortfolioGateContext {
            manifest,
            configs,
            sym_idx,
            frame: &frame,
            reserved_before: portfolio_reserved_gross,
            has_shared_budget: shared_hedge_budget.is_some(),
            quota_util_pct,
            sym_reserved_gross: &sym_reserved_gross,
            sym_edges_bps: &sym_edges_bps,
            sym_off_hours: &sym_off_hours,
            sym_imrs: &sym_imrs,
            total_capital_usd,
            allocator_state: &allocator_state,
            allocator_blocked_entries: &allocator_blocked_entries,
        };
        sessions[sym_idx].advance(&frame, &|cand| {
            same_kernel_portfolio::evaluate_portfolio_entry_gate(&gate_ctx, cand)
        })?;

        let Metrics {
            gross: new_gross,
            reserved: new_reserved,
            entry_reserved: new_entry_reserved,
            equity: new_eq,
        } = sessions[sym_idx].metrics();
        portfolio_gross = (portfolio_gross - sym_gross[sym_idx] + new_gross).max(0.0);
        sym_gross[sym_idx] = new_gross;
        peak_portfolio_gross_notional_usd = peak_portfolio_gross_notional_usd.max(portfolio_gross);

        portfolio_reserved_gross =
            (portfolio_reserved_gross - sym_reserved_gross[sym_idx] + new_reserved).max(0.0);
        sym_reserved_gross[sym_idx] = new_reserved;
        peak_portfolio_reserved_gross_notional_usd =
            peak_portfolio_reserved_gross_notional_usd.max(portfolio_reserved_gross);

        portfolio_entry_reserved_gross = (portfolio_entry_reserved_gross
            - sym_entry_reserved_gross[sym_idx]
            + new_entry_reserved)
            .max(0.0);
        sym_entry_reserved_gross[sym_idx] = new_entry_reserved;
        peak_portfolio_entry_reserved_gross_notional_usd =
            peak_portfolio_entry_reserved_gross_notional_usd.max(portfolio_entry_reserved_gross);
        if let Some(cap) = manifest.portfolio_max_gross_notional_usd
            && (portfolio_gross > cap + 1e-9 || portfolio_reserved_gross > cap + 1e-9)
            && portfolio_entry_reserved_gross <= cap + 0.01
        {
            mtm_drift_above_cap_events += 1;
        }

        portfolio_equity_delta += new_eq - sym_eq_delta[sym_idx];
        sym_eq_delta[sym_idx] = new_eq;
        peak_portfolio_equity_delta = peak_portfolio_equity_delta.max(portfolio_equity_delta);
        max_portfolio_drawdown_usd =
            max_portfolio_drawdown_usd.max(peak_portfolio_equity_delta - portfolio_equity_delta);

        if let Some((_, observed_books)) = &mut allocator_state {
            let vis = sessions[sym_idx].visible_books(frame.now_ms);
            if let Some((ref vp, ref vh)) = vis {
                sym_edges_bps[sym_idx] =
                    same_kernel_helpers::compute_visible_pair_edge_bps(&configs[sym_idx], vp, vh);
            }
            observed_books[sym_idx] = vis;
        }
        if let Some(next_f) = streams[sym_idx].next_frame()? {
            heap.push(Reverse((next_f.now_ms, sym_idx)));
            current_frames[sym_idx] = Some(next_f);
        }
    }

    let mut reports_and_blocked = Vec::with_capacity(n);
    for session in sessions {
        reports_and_blocked.push(session.finish()?);
    }
    Ok(same_kernel_portfolio::finalize_portfolio_report(
        manifest,
        reports_and_blocked,
        peak_portfolio_gross_notional_usd,
        peak_portfolio_reserved_gross_notional_usd,
        peak_portfolio_entry_reserved_gross_notional_usd,
        mtm_drift_above_cap_events,
        max_portfolio_drawdown_usd,
        allocator_blocked_entries.get(),
    ))
}
