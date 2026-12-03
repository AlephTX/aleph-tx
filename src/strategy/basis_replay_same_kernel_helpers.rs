use super::*;

pub(super) fn compute_visible_pair_edge_bps(
    cfg: &BasisReplayConfig,
    vis_p: &NormalizedLegBook,
    vis_h: &NormalizedLegBook,
) -> f64 {
    let pa = vis_p.ask_px.to_f64().unwrap_or(0.0);
    let pb = vis_p.bid_px.to_f64().unwrap_or(0.0);
    let ha = vis_h.ask_px.to_f64().unwrap_or(0.0);
    let hb = vis_h.bid_px.to_f64().unwrap_or(0.0);
    if pa > 0.0 && ha > 0.0 {
        let fee = effective_core_with_roundtrip_fee_gate(cfg).total_roundtrip_fee_bps();
        ((hb / pa - 1.0).max(pb / ha - 1.0) * 1e4 - fee).max(0.0)
    } else {
        0.0
    }
}

pub(super) fn session_is_off_hours_at(cfg: &BasisReplayConfig, now_ms: u64) -> bool {
    let regime = if cfg.use_dynamic_session_regime {
        session_regime_at(now_ms)
    } else {
        cfg.tape_session_regime
    };
    regime != SessionRegime::UsRth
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
            Some(c @ ReplayLegBudgetConfig::LighterStandard(lb))
                if lb.window_ms != LighterStandardBudget::WINDOW_MS
                    || lb.max_creates_per_window
                        != LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                    || lb.max_cancels_per_window
                        != LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                    || lb.max_rest_per_window != LighterStandardBudget::HARD_CAP_PER_MIN =>
            {
                Some(Rc::new(RefCell::new(ReplayLegBudget::from_config(c)?)))
            }
            Some(ReplayLegBudgetConfig::LighterStandard(_)) | None => None,
        }
    };
    Ok((primary_budget, hedge_budget))
}

impl<'a> ReplaySession<'a> {
    pub(super) fn delayed_books_at(
        &mut self,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let vp = self.runner.primary_feed.advance_to(now_ms)?;
        let vh = self.runner.hedge_feed.advance_to(now_ms)?;
        let vis_p = if self.cfg.execution_latency.primary_feed_delay_ms == 0
            && let Some(dep) = self.runner.depletion.as_mut()
        {
            dep.materialized_book(PairedLeg::Primary, &vp, true)
        } else {
            vp
        };
        let vis_h = if self.cfg.execution_latency.hedge_feed_delay_ms == 0
            && let Some(dep) = self.runner.depletion.as_mut()
        {
            dep.materialized_book(PairedLeg::Hedge, &vh, true)
        } else {
            vh
        };
        Some((vis_p, vis_h))
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn delayed_books_at(
        &mut self,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let vp = self.primary_feed.advance_to(now_ms)?;
        let vh = self.hedge_feed.advance_to(now_ms)?;
        Some((
            self.vis_book(
                PairedLeg::Primary,
                self.cfg.execution_latency.primary_feed_delay_ms,
                vp,
            ),
            self.vis_book(
                PairedLeg::Hedge,
                self.cfg.execution_latency.hedge_feed_delay_ms,
                vh,
            ),
        ))
    }

    pub(super) fn process_pending_cancels(&mut self, frame: &BasisReplayFrame) -> Result<()> {
        if self.pending_cancels.is_empty() {
            return Ok(());
        }
        let now_ms = frame.now_ms;
        let drained = std::mem::take(&mut self.pending_cancels);
        let mut still = Vec::with_capacity(drained.len());
        for mut pc in drained {
            if now_ms >= pc.ack_ms {
                self.st.needs_reconcile = true;
                continue;
            }
            if now_ms < pc.sent_ms || now_ms < pc.active_from_ms {
                still.push(pc);
                continue;
            }
            let (raw_book, step_size, fee_bps, leg_pos, leg_cost) = match pc.leg {
                PairedLeg::Primary => (
                    &frame.primary,
                    self.cfg.constraints.primary_step_size,
                    self.cfg.primary_taker_fee_bps,
                    &mut self.inv_primary,
                    &mut self.primary_cost,
                ),
                PairedLeg::Hedge => (
                    &frame.hedge,
                    self.cfg.constraints.hedge_step_size,
                    self.cfg.hedge_taker_fee_bps,
                    &mut self.inv_hedge,
                    &mut self.hedge_cost,
                ),
            };
            let (filled, _vwap, _fee_usd, _realized_usd) = execute_leg_with_depletion_vwap(
                pc.leg,
                raw_book,
                self.depletion.as_mut(),
                BookExecParams {
                    step_size,
                    fee_bps,
                    is_buy: pc.is_buy,
                    qty: pc.qty,
                    limit_price: pc.limit_price,
                    reduce_only: pc.reduce_only,
                },
                leg_pos,
                leg_cost,
                &mut self.ledger,
            )?;
            if filled > Decimal::ZERO {
                self.st.cancel_in_flight_toxic_fills += 1;
                self.st.needs_reconcile = true;
                if pc.leg == PairedLeg::Hedge {
                    self.st.hedge_residual_fills += 1;
                }
                let rem = pc.qty - filled;
                if rem > self.dust {
                    pc.qty = rem;
                    still.push(pc);
                }
            } else {
                still.push(pc);
            }
        }
        self.pending_cancels = still;
        Ok(())
    }
}
