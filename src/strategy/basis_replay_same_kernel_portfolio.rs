//! Same-kernel multi-symbol portfolio replay (`VirtualClock` + `SimVenueGateway`) and
//! Track 02 extension helpers for legacy parity.

use super::*;
use crate::strategy::sequential_basis::{SequentialLeg, SequentialState};
use crate::strategy::track02_allocator::{
    BpsPerPeriod, DepthLevel, EdgePerQuotaAllocator, FundingCarryExitDecision, PairOpportunity,
    Track02ExtensionsConfig, cap_paired_clip_notional, evaluate_track02_carry_exit,
};

#[inline]
fn to_depth_levels(levels: &[(Decimal, Decimal)]) -> Vec<DepthLevel> {
    levels
        .iter()
        .filter_map(|(p, s)| {
            Some(DepthLevel {
                price: p.to_f64()?,
                base_size: s.to_f64()?,
            })
        })
        .collect()
}

pub(super) struct LegacyL2DepthClipInput<'a> {
    pub(super) ext: Track02ExtensionsConfig,
    pub(super) constraints: BasisLegConstraints,
    pub(super) direction_primary_buy: bool,
    pub(super) primary_book: &'a NormalizedLegBook,
    pub(super) hedge_book: &'a NormalizedLegBook,
    pub(super) primary_limit_px: Decimal,
    pub(super) hedge_limit_px: Decimal,
    pub(super) qty: Decimal,
}

/// Apply Track 02 L2 depth clip sizing to a paired entry quantity.
///
/// Returns `None` when the capped clip rounds below shared step size (`Hold`).
pub(super) fn apply_legacy_l2_depth_clip(
    inp: LegacyL2DepthClipInput<'_>,
    depth_clipped_counter: &mut u64,
) -> Option<Decimal> {
    let LegacyL2DepthClipInput {
        ext,
        constraints,
        direction_primary_buy,
        primary_book,
        hedge_book,
        primary_limit_px,
        hedge_limit_px,
        qty,
    } = inp;
    let Some(depth_cfg) = ext.l2_depth_clip else {
        return Some(qty);
    };
    let p_lvls = to_depth_levels(if direction_primary_buy {
        &primary_book.asks
    } else {
        &primary_book.bids
    });
    let h_lvls = to_depth_levels(if !direction_primary_buy {
        &hedge_book.asks
    } else {
        &hedge_book.bids
    });
    let ref_px = primary_limit_px.max(hedge_limit_px).to_f64().unwrap_or(0.0);
    let desired_usd = qty.to_f64().unwrap_or(0.0) * ref_px;
    let capped_usd = cap_paired_clip_notional(depth_cfg, desired_usd, &p_lvls, &h_lvls);
    if capped_usd + 1e-9 < desired_usd && ref_px > 0.0 {
        *depth_clipped_counter += 1;
        let capped_dec = Decimal::from_f64_retain(capped_usd / ref_px).unwrap_or(Decimal::ZERO);
        let q = if capped_dec > Decimal::ZERO {
            quantize_shared_step_qty(
                capped_dec,
                constraints.primary_step_size,
                constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        if q <= Decimal::ZERO {
            return None;
        }
        return Some(q);
    }
    Some(qty)
}

/// Evaluate Track 02 funding-carry exit policy before legacy exit dispatch.
///
/// Returns `None` when [`FundingCarryExitDecision::HoldForCarry`] keeps the position open,
/// or `Some((primary_limit_px, hedge_limit_px))` otherwise.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_legacy_carry_exit(
    ext: Track02ExtensionsConfig,
    inv_primary: Decimal,
    funding_clock: Option<FundingClockSample>,
    primary_book: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    now_ms: u64,
    position_opened_ms: Option<u64>,
    flatten_slippage_bps: f64,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    carry_holds: &mut u64,
    carry_urgent_flattens: &mut u64,
) -> Option<(Decimal, Decimal)> {
    let e_mid = (primary_book.bid_px + primary_book.ask_px) * Decimal::new(5, 1);
    let l_mid = (hedge_book.bid_px + hedge_book.ask_px) * Decimal::new(5, 1);
    let rem_bps = if e_mid > Decimal::ZERO && l_mid > Decimal::ZERO {
        (((l_mid - e_mid) / e_mid).to_f64().unwrap_or(0.0) * 10_000.0).abs()
    } else {
        0.0
    };
    let carry_per_period = funding_clock.map_or(0.0, |fc| {
        if inv_primary >= Decimal::ZERO {
            fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
        } else {
            fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
        }
    });
    let held_ms = now_ms.saturating_sub(position_opened_ms.unwrap_or(now_ms));
    match evaluate_track02_carry_exit(&ext, BpsPerPeriod(carry_per_period), rem_bps, held_ms) {
        Some(FundingCarryExitDecision::HoldForCarry) => {
            *carry_holds += 1;
            None
        }
        Some(FundingCarryExitDecision::UrgentFlatten) => {
            *carry_urgent_flattens += 1;
            let slip =
                Decimal::from_f64_retain(flatten_slippage_bps / 10_000.0).unwrap_or(Decimal::ZERO);
            let p_px = if direction_primary_buy {
                primary_book.ask_px * (Decimal::ONE + slip)
            } else {
                primary_book.bid_px * (Decimal::ONE - slip)
            };
            let h_px = if !direction_primary_buy {
                hedge_book.ask_px * (Decimal::ONE + slip)
            } else {
                hedge_book.bid_px * (Decimal::ONE - slip)
            };
            Some((p_px, h_px))
        }
        Some(FundingCarryExitDecision::PassiveUnwind) | None => {
            Some((primary_limit_px, hedge_limit_px))
        }
    }
}

/// Apply Track 02 [`HybridHedgePlanner`] adjustment during legacy orphan unwind dispatch.
pub(super) fn apply_legacy_hybrid_hedge(
    ext: Option<Track02ExtensionsConfig>,
    book: &NormalizedLegBook,
    is_buy: bool,
    qty: Decimal,
    elapsed_ms: u64,
    default_limit_px: Decimal,
    hybrid_plans: &mut u64,
) -> Decimal {
    let Some(planner) = ext.and_then(|e| e.hybrid_hedge) else {
        return default_limit_px;
    };
    let max_wait = ext.map_or(500, |e| e.hybrid_max_passive_wait_ms.max(1));
    let sp_bps = if book.bid_px > Decimal::ZERO {
        ((book.ask_px - book.bid_px) / book.bid_px * Decimal::new(10_000, 0))
            .to_f64()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let split = planner.plan(qty.to_f64().unwrap_or(0.0), sp_bps, elapsed_ms, max_wait);
    *hybrid_plans += 1;
    if split.passive_post_only_base > split.urgent_ioc_base && split.passive_post_only_base > 0.0 {
        if is_buy { book.bid_px } else { book.ask_px }
    } else {
        default_limit_px
    }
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
    pub(super) sym_edges_bps: &'a [f64],
    pub(super) sym_off_hours: &'a [bool],
    pub(super) sym_imrs: &'a [f64],
    pub(super) total_capital_usd: f64,
    pub(super) allocator_state: &'a Option<(EdgePerQuotaConfig, Vec<Option<BasisReplayFrame>>)>,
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
        let n = ctx.manifest.entries.len();
        let used_margin: f64 = ctx
            .sym_reserved_gross
            .iter()
            .enumerate()
            .map(|(i, &g)| {
                let mult = if ctx.sym_off_hours[i] {
                    alloc_cfg.off_hours_imr_multiplier.max(1.0)
                } else {
                    1.0
                };
                0.5 * g * ctx.sym_imrs[i] * mult
            })
            .sum();
        let cap_margin = gross_cap.map_or(ctx.total_capital_usd * 0.20, |cap| 0.5 * cap * 0.20);
        let avail_margin = (cap_margin - used_margin).max(0.0);
        let opps: Vec<PairOpportunity> = (0..n)
            .filter(|&i| {
                i == ctx.sym_idx
                    || observed_frames[i].as_ref().is_some_and(|previous| {
                        ctx.configs[i]
                            .core
                            .book_problem(ctx.frame.now_ms, &previous.primary, &previous.hedge)
                            .is_none()
                    })
            })
            .map(|i| PairOpportunity {
                symbol: ctx.manifest.entries[i].symbol.clone(),
                net_expected_edge_bps: if i == ctx.sym_idx {
                    (cand.raw_edge_bp - cand.req_edge_bp + ctx.configs[i].core.entry_bp).max(0.0)
                } else {
                    ctx.sym_edges_bps[i]
                },
                requested_notional_usd: if i == ctx.sym_idx {
                    cand.candidate_usd
                } else {
                    ctx.configs[i].core.clip_usd
                },
                base_imr_fraction: ctx.sym_imrs[i],
                is_off_hours: ctx.sym_off_hours[i],
            })
            .collect();
        let allocs = EdgePerQuotaAllocator::new(*alloc_cfg).allocate(&opps, avail_margin);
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
        portfolio_realized_pnl_usd,
        portfolio_fees_usd,
        portfolio_net_cash_usd,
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

pub(super) fn build_same_kernel_budgets(
    cfg: &BasisReplayConfig,
    shared_hedge_budget: Option<SharedBudgetHandle>,
) -> Result<(Option<SharedBudgetHandle>, Option<SharedBudgetHandle>)> {
    let primary_cfg = cfg.execution_latency.primary_order_budget.or_else(|| {
        cfg.execution_latency
            .order_budget
            .map(ReplayLegBudgetConfig::SlidingWindow)
    });
    let primary_budget = primary_cfg
        .map(|c| ReplayLegBudget::from_config(c).map(|b| Rc::new(RefCell::new(b))))
        .transpose()?;
    let hedge_budget = if let Some(shared) = shared_hedge_budget {
        Some(shared)
    } else {
        let hedge_cfg = cfg.execution_latency.hedge_order_budget.or_else(|| {
            cfg.execution_latency
                .order_budget
                .map(ReplayLegBudgetConfig::SlidingWindow)
        });
        match hedge_cfg {
            Some(c @ ReplayLegBudgetConfig::SlidingWindow(_)) => {
                Some(Rc::new(RefCell::new(ReplayLegBudget::from_config(c)?)))
            }
            Some(ReplayLegBudgetConfig::LighterStandard(_)) | None => None,
        }
    };
    Ok((primary_budget, hedge_budget))
}

impl<'a> same_kernel::SameKernelSession<'a> {
    fn budget_for_leg(&self, leg: SequentialLeg) -> Option<&SharedBudgetHandle> {
        match leg {
            SequentialLeg::Entropy => self.primary_budget.as_ref(),
            SequentialLeg::Lighter => self.hedge_budget.as_ref(),
        }
    }

    pub(super) fn record_dispatch_budget(&self, leg: SequentialLeg, now_ms: u64) {
        record_replay_leg_dispatch(self.budget_for_leg(leg), now_ms);
    }

    pub(super) fn record_missed_cancel(&mut self, now_ms: u64, order: &SameKernelPendingOrder) {
        let cancel_delay = self.cfg.execution_latency.cancel_delay_ms;
        if cancel_delay == 0 || order.qty <= Decimal::ZERO {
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
            qty: order.qty,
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

    pub(super) fn trigger_rate_limit(
        &mut self,
        leg: PairedLeg,
        now_ms: u64,
        retry_after_ms: Option<u64>,
    ) {
        let seq_leg = match leg {
            PairedLeg::Primary => SequentialLeg::Entropy,
            PairedLeg::Hedge => SequentialLeg::Lighter,
        };
        let _ = self
            .engine
            .budget_mut()
            .record_rate_limit(seq_leg, now_ms, retry_after_ms);
        let budget = match leg {
            PairedLeg::Primary => self.primary_budget.as_ref(),
            PairedLeg::Hedge => self.hedge_budget.as_ref(),
        };
        if let Some(b) = budget {
            let _ = b
                .borrow_mut()
                .record_rate_limit_with_retry(now_ms, retry_after_ms);
        }
        if let Some(ra) = retry_after_ms {
            let idx = usize::from(leg == PairedLeg::Hedge);
            self.synthetic_rate_limit_until_ms[idx] =
                self.synthetic_rate_limit_until_ms[idx].max(now_ms.saturating_add(ra));
        }
    }

    #[inline]
    pub(super) fn current_gross_notional_usd(&self) -> f64 {
        self.inv_primary.abs().to_f64().unwrap_or(0.0) * self.last_pm
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0) * self.last_hm
    }

    fn reserved_pending_entry_notional_usd(&self) -> f64 {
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
            let px = ord.limit_price.to_f64().unwrap_or(match ord.leg {
                SequentialLeg::Entropy => self.last_pm,
                SequentialLeg::Lighter => self.last_hm,
            });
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
        for pc in &self.pending_cancels {
            if !pc.was_entry {
                continue;
            }
            let q = pc.qty.to_f64().unwrap_or(0.0);
            let px = pc.limit_price.to_f64().unwrap_or(match pc.leg {
                PairedLeg::Primary => self.last_pm,
                PairedLeg::Hedge => self.last_hm,
            });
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
        let port_blocked = self.st.portfolio_notional_blocked_entries;
        let _ = self
            .entropy_gw
            .reconcile_open_orders(self.entropy_market_id)?;
        let _ = self
            .lighter_gw
            .reconcile_open_orders(self.lighter_market_id)?;
        let rep = build_basis_replay_report(FinalizeReportInput {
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
            cancel_in_flight_toxic_fills: 0,
            residual_reserve_blocked_entries: self.engine.counters.residual_reserve_blocked_entries,
            drain_flatten_fills: self.st.drain_flatten_fills,
            toxicity_blocked_entries: self.engine.counters.toxicity_blocked_entries,
            track02_depth_clipped_entries: self.engine.counters.track02_depth_clipped_entries,
            track02_hybrid_hedge_plans: self.engine.counters.track02_hybrid_hedge_plans,
            track02_carry_holds: self.engine.counters.track02_carry_holds,
            track02_carry_urgent_flattens: self.engine.counters.track02_carry_urgent_flattens,
        })?;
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
    let shared_hedge_budget = manifest
        .shared_hedge_budget
        .map(|b| ReplayLegBudget::from_config(b).map(|rb| Rc::new(RefCell::new(rb))))
        .transpose()?;
    let n = manifest.entries.len();
    let mut sessions = Vec::with_capacity(n);
    for (sym_idx, cfg) in configs.iter().enumerate() {
        sessions.push(same_kernel::SameKernelSession::new_with_budgets(
            cfg,
            shared_hedge_budget.clone(),
            sym_idx,
        )?);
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

    let mut fired_manifest_bursts = vec![false; manifest.synthetic_rate_limit_bursts.len()];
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
        .map(|cfg| (cfg, vec![None::<BasisReplayFrame>; n]));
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
        let pa = frame.primary.ask_px.to_f64().unwrap_or(0.0);
        let pb = frame.primary.bid_px.to_f64().unwrap_or(0.0);
        let ha = frame.hedge.ask_px.to_f64().unwrap_or(0.0);
        let hb = frame.hedge.bid_px.to_f64().unwrap_or(0.0);
        if pa > 0.0 && ha > 0.0 {
            let fee =
                effective_core_with_roundtrip_fee_gate(&configs[sym_idx]).total_roundtrip_fee_bps();
            sym_edges_bps[sym_idx] = ((hb / pa - 1.0).max(pb / ha - 1.0) * 1e4 - fee).max(0.0);
        }
        sym_off_hours[sym_idx] = session_regime_at(frame.now_ms) != SessionRegime::UsRth;

        for (b_idx, burst) in manifest.synthetic_rate_limit_bursts.iter().enumerate() {
            if !fired_manifest_bursts[b_idx] && frame.now_ms >= burst.trigger_at_ms {
                fired_manifest_bursts[b_idx] = true;
                if burst.leg == PairedLeg::Hedge
                    && let Some(ref sb) = shared_hedge_budget
                {
                    let _ = sb
                        .borrow_mut()
                        .record_rate_limit_with_retry(frame.now_ms, burst.retry_after_ms);
                } else {
                    for sess in &mut sessions {
                        sess.trigger_rate_limit(burst.leg, frame.now_ms, burst.retry_after_ms);
                    }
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

        let gate_ctx = PortfolioGateContext {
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
        sessions[sym_idx].step_frame_with_gate(
            &frame,
            Some(&|cand| evaluate_portfolio_entry_gate(&gate_ctx, cand)),
        )?;

        let new_gross = sessions[sym_idx].current_gross_notional_usd();
        portfolio_gross = (portfolio_gross - sym_gross[sym_idx] + new_gross).max(0.0);
        sym_gross[sym_idx] = new_gross;
        peak_portfolio_gross_notional_usd = peak_portfolio_gross_notional_usd.max(portfolio_gross);

        let new_reserved = sessions[sym_idx].current_reserved_gross_notional_usd();
        portfolio_reserved_gross =
            (portfolio_reserved_gross - sym_reserved_gross[sym_idx] + new_reserved).max(0.0);
        sym_reserved_gross[sym_idx] = new_reserved;
        peak_portfolio_reserved_gross_notional_usd =
            peak_portfolio_reserved_gross_notional_usd.max(portfolio_reserved_gross);

        let new_entry_reserved = sessions[sym_idx].current_entry_reserved_gross_notional_usd();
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

        let new_eq = sessions[sym_idx].current_mid_equity_delta_usd();
        portfolio_equity_delta += new_eq - sym_eq_delta[sym_idx];
        sym_eq_delta[sym_idx] = new_eq;
        peak_portfolio_equity_delta = peak_portfolio_equity_delta.max(portfolio_equity_delta);
        max_portfolio_drawdown_usd =
            max_portfolio_drawdown_usd.max(peak_portfolio_equity_delta - portfolio_equity_delta);

        if let Some((_, observed_frames)) = &mut allocator_state {
            observed_frames[sym_idx] = Some(frame);
        }
        if let Some(next_f) = streams[sym_idx].next_frame()? {
            heap.push(Reverse((next_f.now_ms, sym_idx)));
            current_frames[sym_idx] = Some(next_f);
        }
    }

    let mut reports_and_blocked = Vec::with_capacity(n);
    for session in sessions {
        reports_and_blocked.push(session.finalize_with_portfolio_stats()?);
    }
    Ok(finalize_portfolio_report(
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

/// Same-kernel in-memory portfolio replay entry point mirroring [`run_portfolio_basis_replay`].
pub fn run_same_kernel_portfolio_basis_replay(
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: Vec<Vec<BasisReplayFrame>>,
) -> Result<PortfolioBasisReplayReport> {
    let (effective_configs, mut iters) = prepare_portfolio_streams(manifest, configs, streams)?;
    run_same_kernel_portfolio_with_streams(manifest, &effective_configs, &mut iters)
}
