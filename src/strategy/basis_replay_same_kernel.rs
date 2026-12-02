use super::*;
use crate::strategy::sequential_basis::{
    SequentialAction, SequentialBasisEngine, SequentialLeg, SequentialLegConstraints,
    SequentialState,
};

struct SameKernelSession<'a> {
    cfg: &'a BasisReplayConfig,
    clock: VirtualClock,
    entropy_gw: SimVenueGateway<VirtualClock>,
    lighter_gw: SimVenueGateway<VirtualClock>,
    entropy_market_id: VenueMarketId,
    lighter_market_id: VenueMarketId,
    engine: SequentialBasisEngine,
    daily_loss: DailyLossGuard,
    depletion: Option<BookDepletionState>,
    primary_feed: FeedDelayBuffer,
    hedge_feed: FeedDelayBuffer,
    pending_orders: Vec<SameKernelPendingOrder>,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    primary_cost: Decimal,
    hedge_cost: Decimal,
    ledger: ReplayCashLedger,
    jitter_state: Option<u64>,
    last_cancel_or_order_ms: Option<u64>,
    fired_config_bursts: Vec<bool>,
    dust: Decimal,
    last_primary: Option<NormalizedLegBook>,
    last_hedge: Option<NormalizedLegBook>,
    st: SameKernelStats,
}

impl<'a> SameKernelSession<'a> {
    fn new(cfg: &'a BasisReplayConfig, sym_idx: usize) -> Result<Self> {
        let clock = VirtualClock::new(cfg.window.warmup_start_ms);
        let entropy_gw = SimVenueGateway::new(VenueId::HYPERLIQUID, clock.clone());
        let lighter_gw = SimVenueGateway::new(VenueId::LIGHTER_CORE, clock.clone());
        let sq_cfg = build_sequential_config_for_parity(cfg);
        let sq_constraints = SequentialLegConstraints::from_basis_constraints(&cfg.constraints)?;
        let lighter_mkt = VenueMarketId(
            u32::try_from(sq_cfg.lighter_market_id).context("lighter_market_id overflow")?,
        );
        let entropy_mkt = VenueMarketId(120_001);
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
            sim_utc_day(cfg.window.warmup_start_ms),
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
        let burst_len = cfg.execution_latency.synthetic_rate_limit_bursts.len();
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
            pending_orders: Vec::new(),
            inv_primary: Decimal::ZERO,
            inv_hedge: Decimal::ZERO,
            primary_cost: Decimal::ZERO,
            hedge_cost: Decimal::ZERO,
            ledger: ReplayCashLedger {
                cash_usd: cfg.initial_capital_usd,
                realized_pnl_usd: 0.0,
                fees_usd: 0.0,
                traded_notional_usd: 0.0,
            },
            jitter_state,
            last_cancel_or_order_ms: None,
            fired_config_bursts: vec![false; burst_len],
            dust,
            last_primary: None,
            last_hedge: None,
            st: SameKernelStats::default(),
        })
    }

    fn effective_delay_ms(&mut self, leg: SequentialLeg) -> u64 {
        let base = match leg {
            SequentialLeg::Entropy => self.cfg.execution_latency.primary_order_delay_ms,
            SequentialLeg::Lighter => self.cfg.execution_latency.hedge_order_delay_ms,
        };
        let span = self.cfg.execution_latency.order_delay_jitter_ms;
        if span == 0 {
            return base;
        }
        self.jitter_state.as_mut().map_or(base, |st| {
            base.saturating_add(splitmix64_next(st) % span.saturating_add(1))
        })
    }

    fn submit_and_dispatch(
        &mut self,
        req: SameKernelSubmitReq,
        frame: &BasisReplayFrame,
    ) -> Result<Option<SequentialAction>> {
        let delay = self.effective_delay_ms(req.leg);
        let (gw, market_id) = match req.leg {
            SequentialLeg::Entropy => (&mut self.entropy_gw, self.entropy_market_id),
            SequentialLeg::Lighter => (&mut self.lighter_gw, self.lighter_market_id),
        };
        let gw_order_id = gw
            .submit_quote(&OrderSubmitRequest {
                client_id: req.client_id.clone(),
                market_id,
                side: if req.is_buy {
                    OmsSide::Buy
                } else {
                    OmsSide::Sell
                },
                time_in_force: OmsTimeInForce::Gtt,
                reduce_only: req.reduce_only,
                price: req.limit_price,
                qty: req.qty,
            })?
            .order_id;
        self.last_cancel_or_order_ms = Some(frame.now_ms);
        let order = SameKernelPendingOrder {
            kind: req.kind,
            leg: req.leg,
            client_id: req.client_id,
            gw_order_id,
            is_buy: req.is_buy,
            qty: req.qty,
            limit_price: req.limit_price,
            reduce_only: req.reduce_only,
            exec_at_ms: if delay == 0 {
                0
            } else {
                frame.now_ms.saturating_add(delay)
            },
        };
        if order.exec_at_ms > frame.now_ms {
            self.pending_orders.push(order);
            return Ok(None);
        }
        self.finish_gw_order(frame, order)
    }

    fn finish_gw_order(
        &mut self,
        frame: &BasisReplayFrame,
        order: SameKernelPendingOrder,
    ) -> Result<Option<SequentialAction>> {
        let now_ms = frame.now_ms;
        let (filled, avg_px, fee_usd, realized_usd) = {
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
            let (filled, vwap, fee_usd, realized_usd) = execute_leg_with_depletion_vwap(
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
                },
                leg_pos,
                leg_cost,
                &mut self.ledger,
            )?;
            if filled > Decimal::ZERO {
                gw.simulate_fill(&order.client_id, filled, vwap)?;
            }
            if filled < order.qty {
                let _ = gw.cancel_order(market_id, &order.client_id, Some(&order.gw_order_id))?;
            }
            (filled, vwap, fee_usd, realized_usd)
        };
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
        match order.kind {
            SameKernelOrderKind::Leg1 => Ok(Some(self.engine.on_leg1_terminal(
                now_ms,
                mono_ns,
                &order.client_id,
                Some(&order.gw_order_id),
                filled,
                avg_px,
                fee_usd,
                status,
                &frame.primary,
                &frame.hedge,
                &self.daily_loss,
            )?)),
            SameKernelOrderKind::Leg2 { is_entry, is_exit } => {
                if filled > Decimal::ZERO {
                    if is_entry {
                        self.st.entries_filled += 1;
                    }
                    if is_exit {
                        self.st.exits_filled += 1;
                    }
                }
                let next = self.engine.on_leg2_terminal(
                    now_ms,
                    mono_ns,
                    &order.client_id,
                    Some(&order.gw_order_id),
                    filled,
                    avg_px,
                    fee_usd,
                    status,
                    &frame.primary,
                    &frame.hedge,
                    &self.daily_loss,
                )?;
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
                let next = self.engine.on_orphan_unwind_terminal(
                    now_ms,
                    mono_ns,
                    &order.client_id,
                    Some(&order.gw_order_id),
                    filled,
                    avg_px,
                    fee_usd,
                    status,
                    &frame.primary,
                    &frame.hedge,
                    &self.daily_loss,
                )?;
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

    fn dispatch_flatten_leg(
        &mut self,
        leg: SequentialLeg,
        frame: &BasisReplayFrame,
        slip_bps: f64,
        count_as_drain: bool,
    ) -> Result<()> {
        let (pos, step, book) = match leg {
            SequentialLeg::Entropy => (
                self.inv_primary,
                self.cfg.constraints.primary_step_size,
                &frame.primary,
            ),
            SequentialLeg::Lighter => (
                self.inv_hedge,
                self.cfg.constraints.hedge_step_size,
                &frame.hedge,
            ),
        };
        if pos.abs() <= self.dust {
            return Ok(());
        }
        let is_buy = pos < Decimal::ZERO;
        let qty = quantize_step_qty(pos.abs(), step).unwrap_or(Decimal::ZERO);
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        if qty > Decimal::ZERO
            && let Some(limit_price) = replay_protective_limit(touch, is_buy, slip_bps)
        {
            let client_id = self.engine.allocate_client_id(leg);
            let _ = self.submit_and_dispatch(
                SameKernelSubmitReq {
                    kind: SameKernelOrderKind::Flatten { count_as_drain },
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only: true,
                },
                frame,
            )?;
        }
        Ok(())
    }

    fn handle_action(&mut self, frame: &BasisReplayFrame, action: SequentialAction) -> Result<()> {
        let mut cur = action;
        loop {
            let req = match cur {
                SequentialAction::Hold { reason } => {
                    if reason == "rate_budget_blocked" && !self.st.rate_limit_already_blocked_tick {
                        self.st.rate_limit_blocked_entries += 1;
                        self.st.rate_limit_already_blocked_tick = true;
                    }
                    break;
                }
                SequentialAction::DispatchLeg1 {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    ..
                } => SameKernelSubmitReq {
                    kind: SameKernelOrderKind::Leg1,
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                },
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
                    reduce_only,
                },
                SequentialAction::DispatchOrphanUnwind {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    ..
                } => SameKernelSubmitReq {
                    kind: SameKernelOrderKind::OrphanUnwind,
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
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

    fn vis_book(
        &mut self,
        leg: PairedLeg,
        delay_ms: u64,
        raw: NormalizedLegBook,
    ) -> NormalizedLegBook {
        if delay_ms == 0
            && let Some(dep) = self.depletion.as_mut()
        {
            dep.materialized_book(leg, &raw, true)
        } else {
            raw
        }
    }

    fn step_frame(&mut self, frame: &BasisReplayFrame) -> Result<()> {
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
        self.st.prev_ms = now_ms;
        self.clock.set_ms(now_ms);
        self.st.rate_limit_already_blocked_tick = false;

        for (b_idx, burst) in self
            .cfg
            .execution_latency
            .synthetic_rate_limit_bursts
            .iter()
            .enumerate()
        {
            if !self.fired_config_bursts[b_idx] && now_ms >= burst.trigger_at_ms {
                self.fired_config_bursts[b_idx] = true;
                let leg = match burst.leg {
                    PairedLeg::Primary => SequentialLeg::Entropy,
                    PairedLeg::Hedge => SequentialLeg::Lighter,
                };
                let _ =
                    self.engine
                        .budget_mut()
                        .record_rate_limit(leg, now_ms, burst.retry_after_ms);
            }
        }
        let (in_warmup, in_drain) = (
            now_ms < self.cfg.window.eval_start_ms,
            now_ms > self.cfg.window.eval_end_ms,
        );
        if in_warmup {
            self.st.warmup_ticks += 1;
        } else if in_drain {
            self.st.drain_ticks += 1;
        } else {
            self.st.eval_ticks += 1;
            self.st.first_eval_ms.get_or_insert(now_ms);
            if let Some(prev) = self.st.prev_eval_ms {
                self.st.max_eval_gap_ms = self.st.max_eval_gap_ms.max(now_ms.saturating_sub(prev));
            }
            self.st.prev_eval_ms = Some(now_ms);
            self.st.last_eval_ms = Some(now_ms);
        }
        ensure!(
            frame.primary.bid_px > Decimal::ZERO
                && frame.primary.ask_px > frame.primary.bid_px
                && frame.hedge.bid_px > Decimal::ZERO
                && frame.hedge.ask_px > frame.hedge.bid_px,
            "frame {idx}: invalid top prices"
        );
        let pm = ((frame.primary.bid_px + frame.primary.ask_px) * Decimal::new(5, 1))
            .to_f64()
            .context("primary mid overflow")?;
        let hm = ((frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1))
            .to_f64()
            .context("hedge mid overflow")?;
        let fed_p = self.primary_feed.push_and_advance(now_ms, &frame.primary);
        let fed_h = self.hedge_feed.push_and_advance(now_ms, &frame.hedge);
        if let Some(dep) = self.depletion.as_mut() {
            dep.sync_frame(&frame.primary, &frame.hedge);
        }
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
            },
        )? {
            self.st.needs_reconcile = true;
        }

        if !self.pending_orders.is_empty() {
            let drained = std::mem::take(&mut self.pending_orders);
            let mut still = Vec::with_capacity(drained.len());
            let mut followups = Vec::new();
            for ord in drained {
                if ord.exec_at_ms > now_ms {
                    still.push(ord);
                } else if let Some(act) = self.finish_gw_order(frame, ord)? {
                    followups.push(act);
                }
            }
            self.pending_orders = still;
            for act in followups {
                self.handle_action(frame, act)?;
            }
        }

        let gross_ntl = self.inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + self.inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        self.st.peak_gross_notional_usd = self.st.peak_gross_notional_usd.max(gross_ntl);
        let mtm_p = ((frame.primary.bid_px + frame.primary.ask_px) * Decimal::new(5, 1)
            - self.primary_cost)
            * self.inv_primary;
        let mtm_h = ((frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1)
            - self.hedge_cost)
            * self.inv_hedge;
        let equity_usd = self.cfg.initial_capital_usd + self.ledger.realized_pnl_usd
            - self.ledger.fees_usd
            + mtm_p.to_f64().unwrap_or(0.0)
            + mtm_h.to_f64().unwrap_or(0.0);
        ensure!(equity_usd.is_finite(), "frame {idx}: non-finite equity");
        let _ = self.daily_loss.check(equity_usd, sim_utc_day(now_ms));

        if in_drain
            && self.cfg.execution_latency.drain_flatten_positions
            && self.pending_orders.is_empty()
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

        if self.pending_orders.is_empty()
            && let (Some(raw_vp), Some(raw_vh)) = (fed_p, fed_h)
        {
            let vis_p = self.vis_book(
                PairedLeg::Primary,
                self.cfg.execution_latency.primary_feed_delay_ms,
                raw_vp,
            );
            let vis_h = self.vis_book(
                PairedLeg::Hedge,
                self.cfg.execution_latency.hedge_feed_delay_ms,
                raw_vh,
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
            self.engine
                .set_entry_admission_enabled(!in_warmup && !in_drain && !cooldown_blocked);
            let prev_oracle_blocks = self.engine.core().counters.oracle_blocked_entries;
            self.clock.advance_ns(100_000);
            let act = self.engine.on_books_with_context(
                now_ms,
                self.clock.now_monotonic_ns().0,
                &vis_p,
                &vis_h,
                &self.daily_loss,
                frame.reference_oracle_px,
                BasisMarketContext {
                    funding_clock: frame.funding_clock,
                    hedge_rtt_ms: frame.hedge_rtt_ms,
                    realized_vol_bps_per_sqrt_s: frame.realized_vol_bps_per_sqrt_s,
                    ..BasisMarketContext::default()
                },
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
            self.handle_action(frame, act)?;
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
        self.last_primary = Some(frame.primary.clone());
        self.last_hedge = Some(frame.hedge.clone());
        Ok(())
    }

    fn finalize(mut self) -> Result<BasisReplayReport> {
        let _ = self
            .entropy_gw
            .reconcile_open_orders(self.entropy_market_id)?;
        let _ = self
            .lighter_gw
            .reconcile_open_orders(self.lighter_market_id)?;
        build_basis_replay_report(FinalizeReportInput {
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
        })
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
        session.step_frame(frame)?;
    }
    session.finalize()
}
