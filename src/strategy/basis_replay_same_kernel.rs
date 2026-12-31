use super::*;
use crate::strategy::sequential_basis::{
    PortfolioEntryGateDecision, SequentialAction, SequentialBasisEngine, SequentialEntryGate,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput,
    SequentialPortfolioEntryCand, SequentialState,
};

pub(super) struct SameKernelSession<'a> {
    pub(super) cfg: &'a BasisReplayConfig,
    pub(super) clock: VirtualClock,
    pub(super) entropy_gw: SimVenueGateway<VirtualClock>,
    pub(super) lighter_gw: SimVenueGateway<VirtualClock>,
    pub(super) entropy_market_id: VenueMarketId,
    pub(super) lighter_market_id: VenueMarketId,
    pub(super) engine: SequentialBasisEngine,
    pub(super) daily_loss: DailyLossGuard,
    pub(super) depletion: Option<BookDepletionState>,
    pub(super) primary_feed: FeedDelayBuffer,
    pub(super) hedge_feed: FeedDelayBuffer,
    pub(super) primary_budget: Option<SharedBudgetHandle>,
    pub(super) hedge_budget: Option<SharedBudgetHandle>,
    pub(super) pending_orders: Vec<SameKernelPendingOrder>,
    pub(super) pending_cancels: Vec<PendingCancel>,
    pub(super) inv_primary: Decimal,
    pub(super) inv_hedge: Decimal,
    pub(super) primary_cost: Decimal,
    pub(super) hedge_cost: Decimal,
    pub(super) ledger: ReplayCashLedger,
    pub(super) jitter_state: Option<u64>,
    pub(super) last_cancel_or_order_ms: Option<u64>,
    pub(super) pending_bursts: VecDeque<SyntheticRateLimitBurst>,
    pub(super) synthetic_rate_limit_until_ms: [u64; 2],
    pub(super) dust: Decimal,
    pub(super) last_primary: Option<NormalizedLegBook>,
    pub(super) last_hedge: Option<NormalizedLegBook>,
    pub(super) last_visible_primary: Option<NormalizedLegBook>,
    pub(super) last_visible_hedge: Option<NormalizedLegBook>,
    pub(super) last_pm: f64,
    pub(super) last_hm: f64,
    pub(super) last_mid_eq_delta_by_leg: (f64, f64),
    pub(super) entry_inputs_fresh: bool,
    pub(super) decision_feed_override: Option<(Option<Decimal>, Option<FundingClockSample>)>,
    pub(super) pending_rotation_exit_override:
        Option<crate::strategy::basis_rotation::RotationExitOverride>,
    pub(super) latched_passive_rotation_override:
        Option<crate::strategy::basis_rotation::RotationExitOverride>,
    pub(super) funding_tracker: FundingTimelineTracker,
    pub(super) episodes: Option<same_kernel_episodes::EpisodeRecorder>,
    pub(super) cycles: Option<same_kernel_cycles::CycleRecorder>,
    pub(super) st: SameKernelStats,
}

impl<'a> SameKernelSession<'a> {
    fn new(cfg: &'a BasisReplayConfig, sym_idx: usize) -> Result<Self> {
        Self::new_with_budgets(cfg, None, sym_idx)
    }

    pub(super) fn new_with_budgets(
        cfg: &'a BasisReplayConfig,
        shared_hedge_budget: Option<SharedBudgetHandle>,
        sym_idx: usize,
    ) -> Result<Self> {
        same_kernel_helpers::validate_passive_replay_config(cfg)?;
        let clock = VirtualClock::new(cfg.window.warmup_start_ms);
        let entropy_gw = SimVenueGateway::new(VenueId::HYPERLIQUID, clock.clone());
        let lighter_gw = SimVenueGateway::new(VenueId::LIGHTER_CORE, clock.clone());
        let mut sq_cfg = build_sequential_config_for_parity(cfg);
        let sq_constraints = SequentialLegConstraints::from_basis_constraints(&cfg.constraints)?;
        let lighter_mkt = VenueMarketId(
            u32::try_from(sq_cfg.lighter_market_id).context("lighter_market_id overflow")?,
        );
        let entropy_mkt = VenueMarketId(120_001);
        let (primary_budget, hedge_budget) =
            same_kernel_helpers::build_same_kernel_budgets(cfg, shared_hedge_budget)?;
        // Avoid double-counting when the outer same-kernel session enforces the Lighter budget.
        if hedge_budget.is_some() {
            sq_cfg.lighter_budget.enforced = false;
        }
        let engine = SequentialBasisEngine::with_basis_constraints(
            sq_cfg,
            sq_constraints,
            cfg.constraints,
            entropy_mkt.0,
            1,
        )?;
        let daily_loss = DailyLossGuard::open(
            None,
            cfg.daily_loss_limit_pct,
            cfg.initial_capital_usd,
            utc_day_from_ms(cfg.window.warmup_start_ms),
        )?;
        let dust = cfg
            .constraints
            .primary_step_size
            .min(cfg.constraints.hedge_step_size)
            * Decimal::new(5, 1);
        let jitter_state = cfg
            .execution_latency
            .jitter_seed
            .map(|s| s ^ ((sym_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        Ok(Self {
            cfg,
            clock,
            entropy_gw,
            lighter_gw,
            entropy_market_id: entropy_mkt,
            lighter_market_id: lighter_mkt,
            engine,
            daily_loss,
            depletion: cfg
                .execution_latency
                .enable_book_depletion
                .then(BookDepletionState::default),
            primary_feed: FeedDelayBuffer::new(cfg.execution_latency.primary_feed_delay_ms),
            hedge_feed: FeedDelayBuffer::new(cfg.execution_latency.hedge_feed_delay_ms),
            primary_budget,
            hedge_budget,
            pending_orders: Vec::new(),
            pending_cancels: Vec::new(),
            inv_primary: Decimal::ZERO,
            inv_hedge: Decimal::ZERO,
            primary_cost: Decimal::ZERO,
            hedge_cost: Decimal::ZERO,
            ledger: ReplayCashLedger {
                cash_usd: cfg.initial_capital_usd,
                realized_pnl_usd: 0.0,
                fees_usd: 0.0,
                leg_net_cash_usd: [0.0; 2],
                traded_notional_usd: 0.0,
            },
            jitter_state,
            last_cancel_or_order_ms: None,
            pending_bursts: SyntheticRateLimitBurst::scheduled(
                &cfg.execution_latency.synthetic_rate_limit_bursts,
            ),
            synthetic_rate_limit_until_ms: [0, 0],
            dust,
            last_primary: None,
            last_hedge: None,
            last_visible_primary: None,
            last_visible_hedge: None,
            last_pm: 0.0,
            last_hm: 0.0,
            last_mid_eq_delta_by_leg: (0.0, 0.0),
            entry_inputs_fresh: true,
            decision_feed_override: None,
            pending_rotation_exit_override: None,
            latched_passive_rotation_override: None,
            funding_tracker: FundingTimelineTracker::new(cfg.track02_extensions).with_episode_cash(
                cfg.execution_latency.episode_ledger || cfg.execution_latency.cycle_ledger,
            ),
            episodes: cfg.execution_latency.episode_ledger.then(Default::default),
            cycles: cfg.execution_latency.cycle_ledger.then(Default::default),
            st: SameKernelStats::default(),
        })
    }

    pub(super) fn finish_gw_order(
        &mut self,
        frame: &BasisReplayFrame,
        order: SameKernelPendingOrder,
    ) -> Result<Option<SequentialAction>> {
        if order.is_passive_leg1() {
            return self.arrive_passive_leg1(frame, order);
        }
        let now_ms = frame.now_ms;
        let settle_scale = self.order_settle_scale(order.leg, frame, order.is_buy);
        let (filled, avg_px, fee_usd, realized_usd, remaining_qty, fill_venue_ms) = {
            let (paired, raw_book, step_size, fee_bps, leg_pos, leg_cost, gw, market_id) =
                match order.leg {
                    SequentialLeg::Entropy => (
                        PairedLeg::Primary,
                        &frame.primary,
                        self.cfg.constraints.primary_step_size,
                        self.cfg.primary_taker_fee_bps,
                        &mut self.inv_primary,
                        &mut self.primary_cost,
                        &mut self.entropy_gw,
                        self.entropy_market_id,
                    ),
                    SequentialLeg::Lighter => (
                        PairedLeg::Hedge,
                        &frame.hedge,
                        self.cfg.constraints.hedge_step_size,
                        self.cfg.hedge_taker_fee_bps,
                        &mut self.inv_hedge,
                        &mut self.hedge_cost,
                        &mut self.lighter_gw,
                        self.lighter_market_id,
                    ),
                };
            decision_clock::validate_arrival(self.cfg, &order, raw_book, now_ms)?;
            let fill_venue_ms = if raw_book.source_ms > 0 {
                raw_book.source_ms
            } else {
                now_ms
            };
            let (filled, vwap, fee_usd, realized_usd) = if order.time_in_force.is_post_only() {
                (Decimal::ZERO, Decimal::ZERO, 0.0, 0.0)
            } else {
                execute_leg_with_depletion_vwap(
                    paired,
                    raw_book,
                    self.depletion.as_mut(),
                    BookExecParams {
                        step_size,
                        fee_bps,
                        is_buy: order.is_buy,
                        qty: order.qty,
                        limit_price: order.limit_price,
                        reduce_only: order.reduce_only,
                        settle_scale,
                    },
                    leg_pos,
                    leg_cost,
                    &mut self.ledger,
                )?
            };
            if filled > Decimal::ZERO {
                gw.simulate_fill(&order.client_id, filled, vwap)?;
            }
            let remaining_qty = (order.qty - filled).max(Decimal::ZERO);
            if remaining_qty > Decimal::ZERO {
                let _ = gw.cancel_order(market_id, &order.client_id, Some(&order.gw_order_id))?;
            }
            (
                filled,
                vwap,
                fee_usd,
                realized_usd,
                remaining_qty,
                fill_venue_ms,
            )
        };
        if remaining_qty > Decimal::ZERO && order.time_in_force.is_post_only() {
            self.record_missed_cancel(now_ms, &order, remaining_qty);
        }
        if filled <= Decimal::ZERO && order.exec_at_ms > 0 {
            self.st.delayed_order_misses += 1;
        }
        self.clock.advance_ns(100_000);
        let mono_ns = self.clock.now_monotonic_ns().0;
        let status = if filled > Decimal::ZERO {
            "filled"
        } else {
            "canceled"
        };
        if (self.episodes.is_some() || self.cycles.is_some())
            && filled > Decimal::ZERO
            && matches!(
                order.kind,
                SameKernelOrderKind::Leg1 { is_entry: true }
                    | SameKernelOrderKind::Leg2 { is_entry: true, .. }
            )
        {
            self.record_ioc_entry_fill(&order, fill_venue_ms, now_ms, filled, avg_px, fee_usd);
        }
        self.record_active_entry_fill(&order, filled, avg_px);
        let vis_primary = self.eval_last_visible_primary_for_terminal(frame);
        let vis_hedge = self.last_visible_hedge.as_ref().unwrap_or(&frame.hedge);
        let term_inp = SequentialLegTerminalInput {
            now_ms,
            mono_ns,
            client_id: &order.client_id,
            venue_order_id: Some(&order.gw_order_id),
            filled_qty: filled,
            avg_fill_px: avg_px,
            fee_usd,
            status_label: status,
            entropy_book: &vis_primary,
            lighter_book: vis_hedge,
            daily_loss: &self.daily_loss,
        };
        match order.kind {
            SameKernelOrderKind::Leg1 { is_entry } => {
                if is_entry && filled > Decimal::ZERO {
                    let is_primary_long = match order.leg {
                        SequentialLeg::Entropy => order.is_buy,
                        SequentialLeg::Lighter => !order.is_buy,
                    };
                    let entry_clock = self
                        .decision_feed_override
                        .map_or(frame.funding_clock, |(_, fc)| fc);
                    self.funding_tracker
                        .observe_entry_carry(entry_clock, is_primary_long);
                } else if !is_entry
                    && filled > Decimal::ZERO
                    && self
                        .cfg
                        .track02_extensions
                        .is_some_and(|e| e.passive_leg1_enabled())
                {
                    self.st
                        .passive_leg1
                        .get_or_insert_with(Default::default)
                        .exits_taker_ioc += 1;
                }
                Ok(Some(self.engine.on_leg1_terminal(term_inp)?))
            }
            SameKernelOrderKind::Leg2 { is_entry, is_exit } => {
                if filled > Decimal::ZERO {
                    if is_entry {
                        self.st.entries_filled += 1;
                    }
                    if is_exit {
                        self.st.exits_filled += 1;
                    }
                }
                let next = self.engine.on_leg2_terminal(term_inp)?;
                if matches!(self.engine.state(), SequentialState::OrphanUnwindActive(_)) {
                    self.st.orphan_detected_ms.get_or_insert(now_ms);
                }
                Ok(Some(next))
            }
            SameKernelOrderKind::OrphanUnwind => {
                if filled > Decimal::ZERO {
                    self.st.orphan_unwind_fills += 1;
                    self.st.orphan_unwind_pnl_usd += realized_usd - fee_usd;
                }
                if let Some(det) = self.st.orphan_detected_ms {
                    self.st.orphan_max_hold_ms =
                        self.st.orphan_max_hold_ms.max(now_ms.saturating_sub(det));
                }
                let next = self.engine.on_orphan_unwind_terminal(term_inp)?;
                if !matches!(self.engine.state(), SequentialState::OrphanUnwindActive(_)) {
                    self.st.orphan_detected_ms = None;
                }
                Ok(Some(next))
            }
            SameKernelOrderKind::EmergencyReduce { reduce_only } => {
                if filled > Decimal::ZERO {
                    match order.leg {
                        SequentialLeg::Entropy if reduce_only => {
                            self.st.primary_adl_reduce_only_fills += 1
                        }
                        SequentialLeg::Lighter => self.st.hedge_residual_fills += 1,
                        SequentialLeg::Entropy => {}
                    }
                }
                self.st.needs_reconcile = true;
                Ok(None)
            }
            SameKernelOrderKind::Flatten { count_as_drain } => {
                if filled > Decimal::ZERO {
                    if count_as_drain {
                        self.st.drain_flatten_fills += 1;
                    } else if order.leg == SequentialLeg::Entropy {
                        self.st.primary_adl_reduce_only_fills += 1;
                    } else {
                        self.st.hedge_residual_fills += 1;
                    }
                }
                self.st.needs_reconcile = true;
                Ok(None)
            }
        }
    }

    pub(super) fn handle_action(
        &mut self,
        frame: &BasisReplayFrame,
        action: SequentialAction,
    ) -> Result<()> {
        let mut cur = action;
        loop {
            let req = match cur {
                SequentialAction::Hold { reason } => {
                    if reason == "rate_budget_blocked" && !self.st.rate_limit_already_blocked_tick {
                        self.st.rate_limit_blocked_entries += 1;
                        self.st.rate_limit_already_blocked_tick = true;
                    } else if reason == "portfolio_notional_blocked" {
                        self.st.portfolio_notional_blocked_entries += 1;
                    } else if reason == "cross_stablecoin_fx_blocked" {
                        self.st.fx_blocked_entries += 1;
                    }
                    break;
                }
                SequentialAction::DispatchLeg1 {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    is_entry,
                    reduce_only,
                    time_in_force,
                    ..
                } => {
                    if is_entry {
                        self.reset_active_entry(leg, is_buy, time_in_force.is_post_only());
                    }
                    SameKernelSubmitReq {
                        kind: SameKernelOrderKind::Leg1 { is_entry },
                        leg,
                        client_id,
                        is_buy,
                        qty,
                        limit_price,
                        time_in_force,
                        reduce_only,
                    }
                }
                SequentialAction::DispatchLeg2 {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    is_entry,
                    is_exit,
                    reduce_only,
                    ..
                } => SameKernelSubmitReq {
                    kind: SameKernelOrderKind::Leg2 { is_entry, is_exit },
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only,
                },
                SequentialAction::DispatchOrphanUnwind {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force,
                    reduce_only,
                    ..
                } => SameKernelSubmitReq {
                    kind: SameKernelOrderKind::OrphanUnwind,
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force,
                    reduce_only,
                },
                SequentialAction::EmergencyReduceLeg {
                    leg,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    if !reduce_only {
                        self.st.non_reduce_only_residual_orders += 1;
                    }
                    let client_id = self.engine.allocate_client_id(leg);
                    SameKernelSubmitReq {
                        kind: SameKernelOrderKind::EmergencyReduce { reduce_only },
                        leg,
                        client_id,
                        is_buy,
                        qty,
                        limit_price,
                        time_in_force: OmsTimeInForce::Ioc,
                        reduce_only,
                    }
                }
                SequentialAction::HaltAndFlatten { .. } => {
                    self.st.adl_halt_count += 1;
                    let slip = self.cfg.core.slippage_bps.max(
                        self.cfg
                            .execution_latency
                            .orphan_unwind
                            .protective_limit_bps,
                    );
                    self.dispatch_flatten_leg(SequentialLeg::Entropy, frame, slip, false)?;
                    self.dispatch_flatten_leg(SequentialLeg::Lighter, frame, slip, false)?;
                    break;
                }
            };
            match self.submit_and_dispatch(req, frame)? {
                Some(n) => cur = n,
                None => break,
            }
        }
        Ok(())
    }

    pub(super) fn step_frame_with_gate(
        &mut self,
        frame: &BasisReplayFrame,
        portfolio_entry_allow: Option<
            &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
        >,
    ) -> Result<()> {
        let idx = self.st.frame_count;
        self.st.frame_count += 1;
        let now_ms = frame.now_ms;
        ensure!(now_ms > 0, "frame {idx}: now_ms must be > 0");
        ensure!(
            now_ms >= self.cfg.window.warmup_start_ms && now_ms <= self.cfg.window.drain_end_ms,
            "frame {idx}: timestamp {now_ms} outside window"
        );
        if self.st.prev_ms > 0 {
            ensure!(
                now_ms > self.st.prev_ms,
                "frame {idx}: non-increasing timestamp"
            );
        }
        let decision_tick = decision_clock::is_decision_tick(self.cfg, self.st.prev_ms, now_ms)?;
        self.st.prev_ms = now_ms;
        self.clock.set_ms(now_ms);
        self.st.rate_limit_already_blocked_tick = false;

        while let Some(burst) = SyntheticRateLimitBurst::next_due(&mut self.pending_bursts, now_ms)
        {
            self.trigger_rate_limit(burst);
        }
        let (in_warmup, in_drain) = (
            now_ms < self.cfg.window.eval_start_ms,
            now_ms > self.cfg.window.eval_end_ms,
        );
        if decision_tick {
            if in_warmup {
                self.st.warmup_ticks += 1;
            } else if in_drain {
                self.st.drain_ticks += 1;
            } else {
                self.st.eval_ticks += 1;
                self.st.first_eval_ms.get_or_insert(now_ms);
                if let Some(prev) = self.st.prev_eval_ms {
                    self.st.max_eval_gap_ms =
                        self.st.max_eval_gap_ms.max(now_ms.saturating_sub(prev));
                }
                self.st.prev_eval_ms = Some(now_ms);
                self.st.last_eval_ms = Some(now_ms);
            }
        }
        ensure!(
            frame.primary.bid_px > Decimal::ZERO
                && frame.primary.ask_px > frame.primary.bid_px
                && frame.hedge.bid_px > Decimal::ZERO
                && frame.hedge.ask_px > frame.hedge.bid_px,
            "frame {idx}: invalid top prices"
        );
        let mut fx_res = self.observe_frame_fx(frame);
        let p_mid_dec = (frame.primary.bid_px + frame.primary.ask_px)
            * Decimal::new(5, 1)
            * self.primary_mtm_scale();
        let h_mid_dec = (frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1);
        let pm = p_mid_dec.to_f64().context("primary mid overflow")?;
        let hm = h_mid_dec.to_f64().context("hedge mid overflow")?;
        // Settle funding strictly on pre-action inventory at each settlement timestamp before fills.
        let scaled_settle = FundingTimelineTracker::scale_primary_leg_settlements(
            &frame.leg_settlements,
            self.primary_mtm_scale(),
        );
        self.funding_tracker.on_frame_pre_action(
            now_ms,
            frame.funding_clock,
            scaled_settle.as_ref().unwrap_or(&frame.leg_settlements),
            self.inv_primary,
            self.inv_hedge,
            pm,
            hm,
        );
        let has_fed_p = self
            .primary_feed
            .push_and_advance_ref(now_ms, &frame.primary)
            .is_some();
        let has_fed_h = self
            .hedge_feed
            .push_and_advance_ref(now_ms, &frame.hedge)
            .is_some();
        if let Some(dep) = self.depletion.as_mut() {
            dep.sync_frame(&frame.primary, &frame.hedge);
        }
        // Only materialize `last_visible_*` pre-decision when an open order or drain flatten can read it.
        let need_pre_visible = !self.no_open_orders()
            || (decision_tick && in_drain && self.cfg.execution_latency.drain_flatten_positions);
        if need_pre_visible {
            if has_fed_p {
                let v = depletion::visible_leg_book_cow(
                    self.cfg.execution_latency.primary_feed_delay_ms,
                    self.primary_feed.latest.as_ref(),
                    &mut self.depletion,
                    PairedLeg::Primary,
                    &frame.primary,
                );
                depletion::store_cow_book(&mut self.last_visible_primary, v);
            }
            if has_fed_h {
                let v = depletion::visible_leg_book_cow(
                    self.cfg.execution_latency.hedge_feed_delay_ms,
                    self.hedge_feed.latest.as_ref(),
                    &mut self.depletion,
                    PairedLeg::Hedge,
                    &frame.hedge,
                );
                depletion::store_cow_book(&mut self.last_visible_hedge, v);
            }
        }
        let adl_p_scale = self.primary_mtm_scale();
        if apply_adl_shock_on_legs(
            frame,
            idx,
            &self.cfg.constraints,
            self.dust,
            &mut AdlLegState {
                inv_primary: &mut self.inv_primary,
                primary_cost: &mut self.primary_cost,
                inv_hedge: &mut self.inv_hedge,
                hedge_cost: &mut self.hedge_cost,
                ledger: &mut self.ledger,
                primary_settle_scale: adl_p_scale,
            },
        )? {
            self.st.needs_reconcile = true;
        }

        self.settle_pending_events_pre_decision(frame)?;

        let gross_ntl = self.inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        self.st.peak_gross_notional_usd = self.st.peak_gross_notional_usd.max(gross_ntl);
        let mtm_p = (p_mid_dec - self.primary_cost) * self.inv_primary;
        let mtm_h = (h_mid_dec - self.hedge_cost) * self.inv_hedge;
        let equity_usd = self.cfg.initial_capital_usd + self.ledger.realized_pnl_usd
            - self.ledger.fees_usd
            + self.funding_tracker.realized_funding_net_usd()
            + mtm_p.to_f64().unwrap_or(0.0)
            + mtm_h.to_f64().unwrap_or(0.0);
        ensure!(equity_usd.is_finite(), "frame {idx}: non-finite equity");
        let _ = self.daily_loss.check(equity_usd, utc_day_from_ms(now_ms));

        if decision_tick
            && in_drain
            && self.cfg.execution_latency.drain_flatten_positions
            && self.no_open_orders()
            && *self.engine.state() == SequentialState::Idle
            && (self.inv_primary.abs() > self.dust || self.inv_hedge.abs() > self.dust)
        {
            let slip = self.cfg.core.slippage_bps.max(
                self.cfg
                    .execution_latency
                    .orphan_unwind
                    .protective_limit_bps,
            );
            self.dispatch_flatten_leg(SequentialLeg::Entropy, frame, slip, true)?;
            self.dispatch_flatten_leg(SequentialLeg::Lighter, frame, slip, true)?;
            if self.pending_orders.is_empty() {
                self.engine.reconcile_positions(
                    self.inv_primary,
                    self.inv_hedge,
                    frame.primary.receipt_ms,
                    frame.hedge.receipt_ms,
                    now_ms,
                );
                self.st.needs_reconcile = false;
            }
        }

        if self.episodes.is_some() || self.cycles.is_some() {
            self.close_episode_if_flat(now_ms);
        }
        if decision_tick && self.no_open_orders() && has_fed_p && has_fed_h {
            let vis_p = depletion::visible_leg_book_cow(
                self.cfg.execution_latency.primary_feed_delay_ms,
                self.primary_feed.latest.as_ref(),
                &mut self.depletion,
                PairedLeg::Primary,
                &frame.primary,
            );
            let vis_h = depletion::visible_leg_book_cow(
                self.cfg.execution_latency.hedge_feed_delay_ms,
                self.hedge_feed.latest.as_ref(),
                &mut self.depletion,
                PairedLeg::Hedge,
                &frame.hedge,
            );
            if self.st.needs_reconcile && *self.engine.state() == SequentialState::Idle {
                self.engine.reconcile_positions(
                    self.inv_primary,
                    self.inv_hedge,
                    vis_p.receipt_ms,
                    vis_h.receipt_ms,
                    now_ms,
                );
                self.st.needs_reconcile = false;
            }
            let cooldown_blocked = self.cfg.execution_latency.cancel_delay_ms > 0
                && self.last_cancel_or_order_ms.is_some_and(|t| {
                    now_ms < t.saturating_add(self.cfg.execution_latency.cancel_delay_ms)
                });
            self.engine.set_entry_admission_enabled(
                self.entry_inputs_fresh && !in_warmup && !in_drain && !cooldown_blocked,
            );
            let prev_oracle_blocks = self.engine.core().counters.oracle_blocked_entries;
            self.clock.advance_ns(100_000);
            let cfg = self.cfg;
            let eff_regime = same_kernel_portfolio::same_kernel_regime(cfg, now_ms, frame.regime);
            let active_reserved_by_leg = self.current_reserved_notional_by_leg_at(pm, hm);
            let active_eq_by_leg = self.current_mid_equity_delta_by_leg_at(p_mid_dec, h_mid_dec);
            let gate_fn = portfolio_entry_allow.map(|allow_fn| {
                move |seq_cand: SequentialPortfolioEntryCand<'_>| {
                    allow_fn(same_kernel_portfolio::make_entry_candidate_from_seq(
                        cfg,
                        eff_regime,
                        seq_cand,
                        active_reserved_by_leg,
                        active_eq_by_leg,
                    ))
                }
            });
            let gate = SequentialEntryGate {
                external_budget_ok: self.admit_external_budget(now_ms),
                portfolio_entry_allow: gate_fn.as_ref().map(|f| {
                    f as &dyn Fn(SequentialPortfolioEntryCand<'_>) -> PortfolioEntryGateDecision
                }),
            };
            let (decision_oracle_px, decision_funding_clock) = self
                .decision_feed_override
                .unwrap_or((frame.reference_oracle_px, frame.funding_clock));
            let act = self.evaluate_books_with_fx(
                frame,
                &vis_p,
                &vis_h,
                decision_oracle_px,
                decision_funding_clock,
                &mut fx_res,
                gate,
            );
            if self.engine.core().counters.oracle_blocked_entries > prev_oracle_blocks {
                self.st.oracle_blocked_ticks += 1;
            }
            if cooldown_blocked
                && !in_warmup
                && !in_drain
                && matches!(
                    act,
                    SequentialAction::Hold {
                        reason: "entry_admission_disabled"
                    }
                )
            {
                self.st.latency_blocked_entries += 1;
            }
            if decision_tick && !in_warmup && !in_drain {
                self.record_episode_path(now_ms, Some(&act));
            }
            if !matches!(act, SequentialAction::Hold { .. }) {
                depletion::store_cow_book(&mut self.last_visible_primary, vis_p);
                depletion::store_cow_book(&mut self.last_visible_hedge, vis_h);
            }
            self.handle_action(frame, act)?;
        } else if decision_tick && !in_warmup && !in_drain {
            self.record_episode_path(now_ms, None);
        }

        if (self.inv_primary + self.inv_hedge).abs() > self.dust {
            let start = *self.st.residual_since_ms.get_or_insert(now_ms);
            self.st.max_unplanned_residual_ms = self
                .st
                .max_unplanned_residual_ms
                .max(now_ms.saturating_sub(start));
        } else {
            self.st.residual_since_ms = None;
        }
        let post_ntl = self.inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        self.st.peak_gross_notional_usd = self.st.peak_gross_notional_usd.max(post_ntl);
        self.observe_cycle_notional(post_ntl);
        self.last_pm = pm;
        self.last_hm = hm;
        self.funding_tracker
            .on_frame_post_action(now_ms, self.inv_primary, self.inv_hedge);
        self.last_mid_eq_delta_by_leg =
            self.current_mid_equity_delta_by_leg_at(p_mid_dec, h_mid_dec);
        if self.inv_primary.abs() > self.dust {
            depletion::clone_book_into(&mut self.last_primary, &frame.primary);
        }
        if self.inv_hedge.abs() > self.dust {
            depletion::clone_book_into(&mut self.last_hedge, &frame.hedge);
        }
        if self.episodes.is_some() || self.cycles.is_some() {
            self.close_episode_if_flat(now_ms);
        }
        Ok(())
    }
}

/// Run [`SequentialBasisEngine`] over `frames` using the shared-kernel [`VirtualClock`] and
/// dual [`SimVenueGateway`] instances (`HYPERLIQUID` + `LIGHTER_CORE`).
pub fn run_same_kernel_basis_replay(
    cfg: &BasisReplayConfig,
    frames: &[BasisReplayFrame],
) -> Result<BasisReplayReport> {
    ensure!(!frames.is_empty(), "basis replay frames must not be empty");
    let mut session = SameKernelSession::new(cfg, 0)?;
    for frame in frames {
        session.step_frame_with_gate(frame, None)?;
    }
    session.finalize_with_portfolio_stats().map(|(rep, _)| rep)
}
