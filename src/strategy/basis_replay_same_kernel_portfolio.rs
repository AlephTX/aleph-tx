//! Same-kernel multi-symbol portfolio replay (`VirtualClock` + `SimVenueGateway`) and
//! Track 02 extension helpers for legacy parity.

#[path = "basis_replay_portfolio_ranking.rs"]
mod portfolio_ranking;

pub(super) use portfolio_ranking::{
    ReplayCompetitorState, make_entry_candidate, same_kernel_regime,
};

pub(super) use super::same_kernel_helpers::{
    LegacyL2DepthClipInput, apply_legacy_carry_exit, apply_legacy_hybrid_hedge,
    apply_legacy_l2_depth_clip, evaluate_legacy_independent_carry_urgent_exit,
};
use super::*;
use crate::strategy::sequential_basis::{SequentialLeg, SequentialState};
use crate::strategy::track02_allocator::{
    EdgePerQuotaAllocator, PairOpportunity, QuotaAllocationContext,
};

/// Per-symbol breakdown inside [`PortfolioBasisReplayReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioSymbolResult {
    pub symbol: String,
    pub venue_pair: String,
    pub portfolio_notional_blocked_entries: u64,
    pub report: BasisReplayReport,
}

/// Aggregated portfolio replay report across symbols sharing Lighter L1 quota and/or gross cap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioBasisReplayReport {
    pub symbol_count: usize,
    pub full_10h_symbol_count: usize,
    pub total_entries_filled: u64,
    pub total_exits_filled: u64,
    pub total_delayed_order_misses: u64,
    pub total_single_leg_orphans: u64,
    pub total_orphan_unwind_fills: u64,
    pub total_rate_limit_blocked_entries: u64,
    pub total_portfolio_notional_blocked_entries: u64,
    pub total_toxicity_blocked_entries: u64,
    pub unhedged_terminal_residual_symbols: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_drain_verified: Option<bool>,
    pub portfolio_realized_pnl_usd: f64,
    pub portfolio_fees_usd: f64,
    pub portfolio_net_cash_usd: f64,
    #[serde(default)]
    pub portfolio_realized_funding_net_usd: f64,
    #[serde(default)]
    pub portfolio_net_cash_with_realized_funding_usd: f64,
    #[serde(default)]
    pub portfolio_unverified_settlement_slots: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_evidence_complete: Option<bool>,
    #[serde(default)]
    pub portfolio_unverified_forecast_funding_estimate_usd: f64,
    pub portfolio_terminal_mtm_unrealized_usd: f64,
    pub portfolio_terminal_net_equity_delta_usd: f64,
    pub portfolio_traded_notional_usd: f64,
    pub portfolio_breakeven_extra_bps: Option<f64>,
    pub peak_portfolio_gross_notional_usd: f64,
    pub peak_portfolio_reserved_gross_notional_usd: f64,
    pub peak_portfolio_entry_reserved_gross_notional_usd: f64,
    pub mtm_drift_above_cap_events: u64,
    pub max_portfolio_drawdown_usd: f64,
    #[serde(default)]
    pub track02_allocator_blocked_entries: u64,
    pub symbols: Vec<PortfolioSymbolResult>,
}

pub(super) type PortfolioAllocatorState = (
    EdgePerQuotaConfig,
    Vec<Option<(NormalizedLegBook, NormalizedLegBook)>>,
);

fn portfolio_terminal_drain_verified(symbols: &[PortfolioSymbolResult]) -> Option<bool> {
    symbols
        .iter()
        .any(|s| s.report.terminal_drain_verified.is_some())
        .then(|| {
            symbols.iter().all(|s| {
                s.report.terminal_drain_verified.unwrap_or_else(|| {
                    s.report.terminal_inv_primary.abs() <= 1e-9
                        && s.report.terminal_inv_hedge.abs() <= 1e-9
                })
            })
        })
}

pub(super) struct PortfolioGateContext<'a> {
    pub(super) manifest: &'a PortfolioReplayManifest,
    pub(super) configs: &'a [BasisReplayConfig],
    pub(super) sym_idx: usize,
    pub(super) frame: &'a BasisReplayFrame,
    pub(super) reserved_before: f64,
    pub(super) has_shared_budget: bool,
    pub(super) quota_util_pct: f64,
    pub(super) sym_reserved_gross: &'a [f64],
    pub(super) sym_off_hours: &'a [bool],
    pub(super) sym_imrs: &'a [f64],
    pub(super) total_capital_usd: f64,
    pub(super) allocator_state: &'a Option<PortfolioAllocatorState>,
    pub(super) competitor_states: &'a [Option<ReplayCompetitorState>],
    pub(super) observed_fx: &'a [Option<crate::strategy::pair_basis::FxQuote>],
    pub(super) allocator_blocked_entries: &'a Cell<u64>,
}

/// Evaluate portfolio gross-notional cap, `quota_priority`, and `track02_allocator` gating.
pub(super) fn evaluate_portfolio_entry_gate(
    ctx: &PortfolioGateContext<'_>,
    cand: PortfolioEntryCandidate,
) -> bool {
    let gross_cap = ctx.manifest.portfolio_max_gross_notional_usd;
    if !gross_cap.is_none_or(|cap| ctx.reserved_before + 2.0 * cand.candidate_usd <= cap) {
        return false;
    }
    if let Some(qp) = ctx.manifest.quota_priority {
        let over_quota = ctx.has_shared_budget && ctx.quota_util_pct > qp.high_water_pct;
        let low_headroom = gross_cap
            .is_some_and(|cap| (cap - ctx.reserved_before) / cap < qp.notional_reserve_frac);
        if (over_quota || low_headroom)
            && cand.raw_edge_bp < cand.req_edge_bp + qp.high_water_extra_edge_bps
        {
            return false;
        }
    }
    if let Some((alloc_cfg, observed_frames)) = ctx.allocator_state {
        let Some(active_net_edge) = cand.vwap_net_edge_bp else {
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
            return false;
        };
        let n = ctx.manifest.entries.len();
        let sym_existing_margin = |i: usize| {
            let mult = if ctx.sym_off_hours[i] {
                alloc_cfg.off_hours_imr_multiplier.max(1.0)
            } else {
                1.0
            };
            0.5 * ctx.sym_reserved_gross[i] * ctx.sym_imrs[i] * mult
        };
        let used_margin: f64 = (0..n).map(sym_existing_margin).sum();
        let cap_margin = gross_cap.map_or(ctx.total_capital_usd * 0.20, |cap| 0.5 * cap * 0.20);
        let avail_margin = (cap_margin - used_margin).max(0.0);
        let port_rem_one_side = gross_cap.map(|cap| 0.5 * (cap - ctx.reserved_before).max(0.0));
        let mut opps = Vec::with_capacity(n);
        for i in 0..n {
            if i == ctx.sym_idx {
                opps.push(PairOpportunity {
                    symbol: ctx.manifest.entries[i].symbol.clone(),
                    net_expected_edge_bps: active_net_edge,
                    requested_notional_usd: cand.candidate_usd,
                    base_imr_fraction: ctx.sym_imrs[i],
                    is_off_hours: ctx.sym_off_hours[i],
                    actionable: true,
                    expected_api_weight: 1.0,
                    existing_symbol_margin_usd: sym_existing_margin(i),
                    min_executable_notional_usd: cand.candidate_usd,
                });
                continue;
            }
            let Some((vp, vh)) = observed_frames[i].as_ref() else {
                continue;
            };
            let Some(comp_state) = ctx.competitor_states.get(i).copied().flatten() else {
                continue;
            };
            let Ok(sibling_fx) = replay_fx::resolve_sibling_fx_scales(
                &ctx.configs[i],
                ctx.observed_fx.get(i).copied().flatten(),
                ctx.frame.now_ms,
            ) else {
                continue;
            };
            let Some(score) = portfolio_ranking::score_visible_replay_competitor_with_state(
                &ctx.configs[i],
                ctx.frame.now_ms,
                vp,
                vh,
                ctx.sym_reserved_gross[i],
                port_rem_one_side,
                comp_state,
                sibling_fx,
            ) else {
                continue;
            };
            opps.push(PairOpportunity {
                symbol: ctx.manifest.entries[i].symbol.clone(),
                net_expected_edge_bps: score.net_edge_bp,
                requested_notional_usd: score.executable_notional_usd,
                base_imr_fraction: ctx.sym_imrs[i],
                is_off_hours: ctx.sym_off_hours[i],
                actionable: true,
                expected_api_weight: 1.0,
                existing_symbol_margin_usd: sym_existing_margin(i),
                min_executable_notional_usd: score.executable_notional_usd,
            });
        }
        let allocs = EdgePerQuotaAllocator::new(*alloc_cfg).allocate_with_context(
            &opps,
            avail_margin,
            QuotaAllocationContext {
                total_margin_budget_usd: Some(cap_margin),
                api_weight_shadow_price_usd: 0.0,
            },
        );
        let target_sym = &ctx.manifest.entries[ctx.sym_idx].symbol;
        let ok = allocs
            .iter()
            .find(|a| &a.symbol == target_sym)
            .is_some_and(|a| a.allocated_notional_usd + 1e-6 >= cand.candidate_usd);
        if !ok {
            ctx.allocator_blocked_entries
                .set(ctx.allocator_blocked_entries.get() + 1);
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn finalize_portfolio_report(
    manifest: &PortfolioReplayManifest,
    reports_and_blocked: Vec<(BasisReplayReport, u64)>,
    peak_portfolio_gross_notional_usd: f64,
    peak_portfolio_reserved_gross_notional_usd: f64,
    peak_portfolio_entry_reserved_gross_notional_usd: f64,
    mtm_drift_above_cap_events: u64,
    max_portfolio_drawdown_usd: f64,
    track02_allocator_blocked_entries: u64,
) -> PortfolioBasisReplayReport {
    let n = manifest.entries.len();
    let mut symbol_results = Vec::with_capacity(n);
    let mut full_10h_symbol_count = 0_usize;
    let mut total_entries_filled = 0_u64;
    let mut total_exits_filled = 0_u64;
    let mut total_delayed_order_misses = 0_u64;
    let mut total_single_leg_orphans = 0_u64;
    let mut total_orphan_unwind_fills = 0_u64;
    let mut total_rate_limit_blocked_entries = 0_u64;
    let mut total_portfolio_notional_blocked_entries = 0_u64;
    let mut total_toxicity_blocked_entries = 0_u64;
    let mut unhedged_terminal_residual_symbols = 0_usize;
    let mut portfolio_realized_pnl_usd = 0.0_f64;
    let mut portfolio_fees_usd = 0.0_f64;
    let mut portfolio_net_cash_usd = 0.0_f64;
    let mut portfolio_realized_funding_net_usd = 0.0_f64;
    let mut portfolio_unverified_settlement_slots = 0_u64;
    let mut portfolio_unverified_forecast_funding_estimate_usd = 0.0_f64;
    let mut portfolio_terminal_mtm_unrealized_usd = 0.0_f64;
    let mut portfolio_terminal_net_equity_delta_usd = 0.0_f64;
    let mut portfolio_traded_notional_usd = 0.0_f64;

    for (idx, (rep, port_blocked)) in reports_and_blocked.into_iter().enumerate() {
        let entry = &manifest.entries[idx];
        if rep.is_full_10h_continuous {
            full_10h_symbol_count += 1;
        }
        total_entries_filled += rep.entries_filled;
        total_exits_filled += rep.exits_filled;
        total_delayed_order_misses += rep.delayed_order_misses;
        total_single_leg_orphans += rep.single_leg_orphans;
        total_orphan_unwind_fills += rep.orphan_unwind_fills;
        total_rate_limit_blocked_entries += rep.rate_limit_blocked_entries;
        total_portfolio_notional_blocked_entries += port_blocked;
        total_toxicity_blocked_entries += rep.toxicity_blocked_entries;
        if (rep.terminal_inv_primary + rep.terminal_inv_hedge).abs() > 1e-9 {
            unhedged_terminal_residual_symbols += 1;
        }
        portfolio_realized_pnl_usd += rep.realized_pnl_usd;
        portfolio_fees_usd += rep.fees_usd;
        portfolio_net_cash_usd += rep.net_cash_usd;
        if let Some(ref attr) = rep.funding_attribution {
            portfolio_realized_funding_net_usd += attr.realized_funding_net_usd;
            portfolio_unverified_settlement_slots += attr.unverified_settlement_slots;
            portfolio_unverified_forecast_funding_estimate_usd +=
                attr.unverified_forecast_funding_estimate_usd;
        }
        portfolio_terminal_mtm_unrealized_usd += rep.terminal_mtm_unrealized_usd;
        portfolio_terminal_net_equity_delta_usd += rep.terminal_net_equity_delta_usd;
        portfolio_traded_notional_usd += rep.traded_notional_usd;

        symbol_results.push(PortfolioSymbolResult {
            symbol: entry.symbol.clone(),
            venue_pair: entry.venue_pair.clone(),
            portfolio_notional_blocked_entries: port_blocked,
            report: rep,
        });
    }

    let portfolio_breakeven_extra_bps = (portfolio_traded_notional_usd > 0.0).then(|| {
        (portfolio_terminal_net_equity_delta_usd / portfolio_traded_notional_usd) * 10_000.0
    });

    PortfolioBasisReplayReport {
        symbol_count: n,
        full_10h_symbol_count,
        total_entries_filled,
        total_exits_filled,
        total_delayed_order_misses,
        total_single_leg_orphans,
        total_orphan_unwind_fills,
        total_rate_limit_blocked_entries,
        total_portfolio_notional_blocked_entries,
        total_toxicity_blocked_entries,
        unhedged_terminal_residual_symbols,
        terminal_drain_verified: portfolio_terminal_drain_verified(&symbol_results),
        portfolio_realized_pnl_usd,
        portfolio_fees_usd,
        portfolio_net_cash_usd,
        portfolio_realized_funding_net_usd,
        portfolio_net_cash_with_realized_funding_usd: portfolio_net_cash_usd
            + portfolio_realized_funding_net_usd,
        portfolio_unverified_settlement_slots,
        funding_evidence_complete: Some(
            symbol_results
                .iter()
                .all(|s| s.report.funding_evidence_complete == Some(true)),
        ),
        portfolio_unverified_forecast_funding_estimate_usd,
        portfolio_terminal_mtm_unrealized_usd,
        portfolio_terminal_net_equity_delta_usd,
        portfolio_traded_notional_usd,
        portfolio_breakeven_extra_bps,
        peak_portfolio_gross_notional_usd,
        peak_portfolio_reserved_gross_notional_usd,
        peak_portfolio_entry_reserved_gross_notional_usd,
        mtm_drift_above_cap_events,
        max_portfolio_drawdown_usd,
        track02_allocator_blocked_entries,
        symbols: symbol_results,
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn budget_for_leg(&self, leg: SequentialLeg) -> Option<&SharedBudgetHandle> {
        match leg {
            SequentialLeg::Entropy => self.primary_budget.as_ref(),
            SequentialLeg::Lighter => self.hedge_budget.as_ref(),
        }
    }

    pub(super) fn no_open_orders(&self) -> bool {
        self.pending_orders.is_empty() && self.st.resting_leg1.is_empty()
    }

    pub(super) fn record_dispatch_budget(&self, leg: SequentialLeg, now_ms: u64) {
        record_replay_leg_dispatch(self.budget_for_leg(leg), now_ms);
    }

    pub(super) fn record_missed_cancel(
        &mut self,
        now_ms: u64,
        order: &SameKernelPendingOrder,
        unfilled_qty: Decimal,
    ) {
        let cancel_delay = self.cfg.execution_latency.cancel_delay_ms;
        if cancel_delay == 0 || unfilled_qty <= Decimal::ZERO || !order.time_in_force.is_post_only()
        {
            return;
        }
        record_replay_leg_cancel(self.budget_for_leg(order.leg), now_ms);
        let paired_leg = match order.leg {
            SequentialLeg::Entropy => PairedLeg::Primary,
            SequentialLeg::Lighter => PairedLeg::Hedge,
        };
        let was_entry = matches!(
            order.kind,
            SameKernelOrderKind::Leg1 { is_entry: true }
                | SameKernelOrderKind::Leg2 { is_entry: true, .. }
        );
        self.pending_cancels.push(PendingCancel {
            leg: paired_leg,
            sent_ms: now_ms,
            ack_ms: now_ms.saturating_add(cancel_delay),
            active_from_ms: order.exec_at_ms,
            is_buy: order.is_buy,
            qty: unfilled_qty,
            limit_price: order.limit_price,
            reduce_only: order.reduce_only,
            was_entry,
            was_orphan_unwind: matches!(order.kind, SameKernelOrderKind::OrphanUnwind),
        });
    }

    pub(super) fn admit_external_budget(&self, now_ms: u64) -> bool {
        now_ms >= self.synthetic_rate_limit_until_ms[0]
            && now_ms >= self.synthetic_rate_limit_until_ms[1]
            && admit_replay_entry_budget(
                self.primary_budget.as_ref(),
                self.hedge_budget.as_ref(),
                now_ms,
            )
    }

    pub(super) fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<ReplayCompetitorState> {
        if now_ms < self.cfg.window.eval_start_ms || now_ms > self.cfg.window.eval_end_ms {
            return None;
        }
        let brake_scale = self.daily_loss.risk_scale();
        if !brake_scale.is_finite() || brake_scale <= 0.0 {
            return None;
        }
        if !self.no_open_orders()
            || !self.pending_cancels.is_empty()
            || !self.entry_inputs_fresh
            || (self.inv_primary + self.inv_hedge).abs() > self.dust
            || !self.engine.peek_competitor_entry_allowed(now_ms)
            || !self
                .engine
                .core()
                .entry_refresh_ready(vis_p.receipt_ms, vis_h.receipt_ms)
        {
            return None;
        }
        if self.cfg.execution_latency.cancel_delay_ms > 0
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
        {
            return None;
        }
        Some(ReplayCompetitorState {
            inv_primary: self.inv_primary,
            dust_qty: self.dust,
            entry_open_ms: self.engine.core().entry_open_ms(),
            brake_scale,
            regime,
        })
    }
}

impl<'a> ReplaySession<'a> {
    pub(super) fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<ReplayCompetitorState> {
        if now_ms < self.cfg.window.eval_start_ms || now_ms > self.cfg.window.eval_end_ms {
            return None;
        }
        let brake_scale = self.runner.daily_loss.risk_scale();
        if !brake_scale.is_finite() || brake_scale <= 0.0 {
            return None;
        }
        if self.runner.has_active_execution()
            || self.runner.entry_cycle.active
            || self.runner.exit_cycle.active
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
        Some(ReplayCompetitorState {
            inv_primary: self.runner.inv_primary,
            dust_qty: self.runner.dust,
            entry_open_ms: self.runner.engine.entry_open_ms(),
            brake_scale,
            regime,
        })
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn trigger_rate_limit(&mut self, burst: SyntheticRateLimitBurst) {
        let budget = leg_budget_ref(burst.leg, &self.primary_budget, &self.hedge_budget);
        if budget.is_none() {
            let leg = match burst.leg {
                PairedLeg::Primary => SequentialLeg::Entropy,
                PairedLeg::Hedge => SequentialLeg::Lighter,
            };
            self.engine.budget_mut().record_rate_limit(
                leg,
                burst.trigger_at_ms,
                burst.retry_after_ms,
            );
        }
        record_replay_rate_limit(budget, &mut self.synthetic_rate_limit_until_ms, burst);
    }

    #[inline]
    pub(super) fn current_gross_notional_usd(&self) -> f64 {
        self.inv_primary.abs().to_f64().unwrap_or(0.0) * self.last_pm
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0) * self.last_hm
    }

    fn reserved_pending_entry_notional_usd(&self) -> f64 {
        let p_scale = self.primary_mtm_scale().to_f64().unwrap_or(1.0);
        let mut total = 0.0;
        for ord in &self.pending_orders {
            let is_entry = matches!(
                ord.kind,
                SameKernelOrderKind::Leg1 { is_entry: true }
                    | SameKernelOrderKind::Leg2 { is_entry: true, .. }
            );
            if !is_entry {
                continue;
            }
            let q = ord.qty.to_f64().unwrap_or(0.0);
            let px = ord.limit_price.to_f64().map_or(
                match ord.leg {
                    SequentialLeg::Entropy => self.last_pm,
                    SequentialLeg::Lighter => self.last_hm,
                },
                |raw| match ord.leg {
                    SequentialLeg::Entropy => raw * p_scale,
                    SequentialLeg::Lighter => raw,
                },
            );
            total += q * px;
            if matches!(ord.kind, SameKernelOrderKind::Leg1 { is_entry: true })
                && let SequentialState::Leg1InFlight(pend) = self.engine.state()
            {
                let px2 = pend.decision_leg2_px.to_f64().unwrap_or(match ord.leg {
                    SequentialLeg::Entropy => self.last_hm,
                    SequentialLeg::Lighter => self.last_pm,
                });
                total += q * px2;
            }
        }
        total += self.resting_leg1_reserved_notional_usd();
        for pc in &self.pending_cancels {
            if !pc.was_entry {
                continue;
            }
            let q = pc.qty.to_f64().unwrap_or(0.0);
            let px = pc.limit_price.to_f64().map_or(
                match pc.leg {
                    PairedLeg::Primary => self.last_pm,
                    PairedLeg::Hedge => self.last_hm,
                },
                |raw| match pc.leg {
                    PairedLeg::Primary => raw * p_scale,
                    PairedLeg::Hedge => raw,
                },
            );
            total += q * px;
        }
        total
    }

    #[inline]
    pub(super) fn current_reserved_gross_notional_usd(&self) -> f64 {
        self.current_gross_notional_usd() + self.reserved_pending_entry_notional_usd()
    }

    #[inline]
    pub(super) fn current_entry_reserved_gross_notional_usd(&self) -> f64 {
        let filled = self.inv_primary.abs().to_f64().unwrap_or(0.0)
            * self.primary_cost.to_f64().unwrap_or(0.0)
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0)
                * self.hedge_cost.to_f64().unwrap_or(0.0);
        filled + self.reserved_pending_entry_notional_usd()
    }

    #[inline]
    pub(super) fn current_mid_equity_delta_usd(&self) -> f64 {
        self.last_mid_eq_delta_usd
    }

    pub(super) fn finalize_with_portfolio_stats(mut self) -> Result<(BasisReplayReport, u64)> {
        if self.cfg.execution_latency.decision_interval_ms.is_some() {
            ensure!(
                self.st.prev_ms == self.cfg.window.drain_end_ms
                    && self.no_open_orders()
                    && self.pending_cancels.is_empty(),
                "independent decision clock needs coverage through terminal drain and all pending arrivals/cancels"
            );
        }
        let port_blocked = self.st.portfolio_notional_blocked_entries;
        let open_primary = self
            .entropy_gw
            .reconcile_open_orders(self.entropy_market_id)?;
        let open_hedge = self
            .lighter_gw
            .reconcile_open_orders(self.lighter_market_id)?;
        let requires_drain_proof = self.cfg.execution_latency.decision_interval_ms.is_some()
            || self
                .cfg
                .track02_extensions
                .is_some_and(|ext| ext.passive_leg1_enabled());
        let terminal_drain_verified = requires_drain_proof.then(|| {
            self.cfg.window.eval_end_ms < self.cfg.window.drain_end_ms
                && self.st.prev_ms == self.cfg.window.drain_end_ms
                && self.no_open_orders()
                && self.pending_cancels.is_empty()
                && open_primary.open_orders.is_empty()
                && open_hedge.open_orders.is_empty()
                && *self.engine.state() == SequentialState::Idle
                && self.inv_primary.abs() <= self.dust
                && self.inv_hedge.abs() <= self.dust
        });
        let mut rep = build_basis_replay_report(FinalizeReportInput {
            cfg: self.cfg,
            frame_count: self.st.frame_count,
            warmup_ticks: self.st.warmup_ticks,
            eval_ticks: self.st.eval_ticks,
            drain_ticks: self.st.drain_ticks,
            first_eval_ms: self.st.first_eval_ms,
            last_eval_ms: self.st.last_eval_ms,
            max_eval_gap_ms: self.st.max_eval_gap_ms,
            max_unplanned_residual_ms: self.st.max_unplanned_residual_ms,
            peak_gross_notional_usd: self.st.peak_gross_notional_usd,
            dust: self.dust,
            inv_primary: self.inv_primary,
            inv_hedge: self.inv_hedge,
            primary_cost: self.primary_cost,
            hedge_cost: self.hedge_cost,
            ledger: &self.ledger,
            daily_loss: &self.daily_loss,
            depletion: self.depletion.as_mut(),
            last_primary: self.last_primary.as_ref(),
            last_hedge: self.last_hedge.as_ref(),
            entries_filled: self.st.entries_filled,
            exits_filled: self.st.exits_filled,
            primary_adl_reduce_only_fills: self.st.primary_adl_reduce_only_fills,
            hedge_residual_fills: self.st.hedge_residual_fills,
            non_reduce_only_residual_orders: self.st.non_reduce_only_residual_orders,
            adl_halt_count: self.st.adl_halt_count,
            oracle_blocked_ticks: self.st.oracle_blocked_ticks,
            rate_limit_blocked_entries: self.st.rate_limit_blocked_entries,
            latency_blocked_entries: self.st.latency_blocked_entries,
            delayed_order_misses: self.st.delayed_order_misses,
            single_leg_orphans: self.engine.counters.orphan_events,
            orphan_unwind_fills: self.st.orphan_unwind_fills,
            orphan_unwind_pnl_usd: self.st.orphan_unwind_pnl_usd,
            orphan_max_hold_ms: self.st.orphan_max_hold_ms,
            cancel_in_flight_toxic_fills: self.st.cancel_in_flight_toxic_fills,
            passive_leg1: self.st.passive_leg1.take(),
            terminal_drain_verified,
            residual_reserve_blocked_entries: self.engine.counters.residual_reserve_blocked_entries,
            drain_flatten_fills: self.st.drain_flatten_fills,
            toxicity_blocked_entries: self.engine.counters.toxicity_blocked_entries,
            track02_depth_clipped_entries: self.engine.counters.track02_depth_clipped_entries,
            track02_hybrid_hedge_plans: self.engine.counters.track02_hybrid_hedge_plans,
            track02_carry_holds: self.engine.counters.track02_carry_holds,
            track02_carry_urgent_flattens: self.engine.counters.track02_carry_urgent_flattens,
            funding_evidence_complete: Some(self.funding_tracker.evidence_complete()),
            funding_attribution: self
                .funding_tracker
                .finalize(self.ledger.realized_pnl_usd - self.ledger.fees_usd),
            fx_blocked_entries: self.st.fx_blocked_entries,
            primary_terminal_fx: self
                .st
                .current_valuation_fx_scales
                .unwrap_or(crate::strategy::pair_basis::FxScaleTriple::PARITY),
        })?;
        rep.episode_ledger = self.finalize_episode_ledger(terminal_drain_verified);
        rep.cycle_ledger = self.finalize_cycle_ledger(terminal_drain_verified);
        Ok((rep, port_blocked))
    }
}

/// Same-kernel multi-symbol portfolio replay using [`same_kernel::SameKernelSession`]
/// (`VirtualClock` + `SimVenueGateway` + [`crate::strategy::sequential_basis::SequentialBasisEngine`])
/// per symbol with shared L1 quota, portfolio gross cap, `quota_priority`, `track02_allocator`,
/// and `track02_extensions`.
pub(super) fn run_same_kernel_portfolio_with_streams(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &mut [BasisTapeStream],
) -> Result<PortfolioBasisReplayReport> {
    portfolio::run::<same_kernel::SameKernelSession>(manifest, configs, streams)
}

/// Same-kernel in-memory portfolio replay entry point mirroring [`run_portfolio_basis_replay`].
pub fn run_same_kernel_portfolio_basis_replay(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> Result<PortfolioBasisReplayReport> {
    let (effective_configs, mut iters) = prepare_portfolio_streams(manifest, configs, streams)?;
    run_same_kernel_portfolio_with_streams(manifest, &effective_configs, &mut iters)
}
