use super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingTrack01Entry {
    pub(super) side: LeadLagSide,
    pub(super) arrive_at_ms: u64,
    pub(super) requested_notional_usd: f64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingTrack01Exit {
    pub(super) arrive_at_ms: u64,
}

impl Track01ArmRuntime {
    pub(super) fn settle_due_orders(
        &mut self,
        now_ms: u64,
        tgt_touch: LeadLagTouch,
        tgt_obs: FeedObservation,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
    ) {
        if let Some(pe) = self.pending_entry
            && now_ms >= pe.arrive_at_ms
        {
            self.pending_entry = None;
            let entry_l1_usd = match pe.side {
                LeadLagSide::Long => tgt_touch.ask * tgt_ask_sz,
                LeadLagSide::Short => tgt_touch.bid * tgt_bid_sz,
            };
            let fill_notional = pe
                .requested_notional_usd
                .min(self.cfg.max_l1_depth_fraction * entry_l1_usd);
            // Already-admitted in-flight entries remain live on the exchange if the session
            // subsequently halts other arms; only new entry admissions check `session_halted`.
            if tgt_obs == FeedObservation::Fresh
                && tgt_touch.valid()
                && entry_l1_usd.is_finite()
                && entry_l1_usd > 0.0
                && fill_notional.is_finite()
                && fill_notional > 0.0
            {
                self.enter(pe.side, tgt_touch, fill_notional);
            } else {
                self.engine.clear_position();
                self.skips += 1;
            }
        }
        if let Some(px) = self.pending_exit
            && now_ms >= px.arrive_at_ms
        {
            self.pending_exit = None;
            if tgt_obs == FeedObservation::Fresh && tgt_touch.valid() {
                if self.exit_with_l1_cap(tgt_touch, tgt_bid_sz, tgt_ask_sz) {
                    self.engine.notify_exit_filled();
                }
            } else if self.open_pos.is_none() {
                self.engine.clear_position();
            } else {
                self.blocks += 1;
            }
        }
    }

    fn exit_with_l1_cap(
        &mut self,
        tgt_touch: LeadLagTouch,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
    ) -> bool {
        let Some(mut pos) = self.open_pos.take() else {
            return true;
        };
        let (exit_px, l1_sz) = match pos.side {
            LeadLagSide::Long => (tgt_touch.bid, tgt_bid_sz),
            LeadLagSide::Short => (tgt_touch.ask, tgt_ask_sz),
        };
        let max_exit_usd = self.cfg.max_l1_depth_fraction * exit_px * l1_sz;
        let full_exit_usd = pos.qty * exit_px;
        if !(exit_px.is_finite()
            && exit_px > 0.0
            && l1_sz.is_finite()
            && max_exit_usd.is_finite()
            && max_exit_usd > 0.0
            && full_exit_usd.is_finite()
            && full_exit_usd > 0.0)
        {
            self.open_pos = Some(pos);
            self.blocks += 1;
            return false;
        }
        let exec_qty = if max_exit_usd < full_exit_usd {
            (max_exit_usd / exit_px).min(pos.qty)
        } else {
            pos.qty
        };
        if exec_qty <= 1e-12 {
            self.open_pos = Some(pos);
            self.blocks += 1;
            return false;
        }
        let frac = (exec_qty / pos.qty).clamp(0.0, 1.0);
        let exit_notional = exec_qty * exit_px;
        let exit_fee = exit_notional * self.cfg.taker_fee_bps * 1e-4;
        let entry_fee_share = pos.entry_fee_usd * frac;
        let gross_pnl = pos.side.sign() * (exit_px - pos.entry_px) * exec_qty;
        let net_trade_pnl = gross_pnl - entry_fee_share - exit_fee;
        self.realized_pnl_usd += gross_pnl - exit_fee;
        self.total_fees_usd += exit_fee;
        self.traded_notional_usd += exit_notional;
        self.trades += 1;
        if net_trade_pnl > 0.0 {
            self.wins += 1;
        }
        let rem_qty = pos.qty - exec_qty;
        if rem_qty > 1e-12 {
            pos.qty = rem_qty;
            pos.notional_usd = (pos.notional_usd * (1.0 - frac)).max(0.0);
            pos.entry_fee_usd = (pos.entry_fee_usd - entry_fee_share).max(0.0);
            self.open_pos = Some(pos);
            false
        } else {
            true
        }
    }

    pub(super) fn schedule_or_enter(
        &mut self,
        now_ms: u64,
        side: LeadLagSide,
        tgt_touch: LeadLagTouch,
        notional: f64,
    ) {
        let delay = self.cfg.strategy.taker_delay_ms;
        if delay == 0 {
            self.enter(side, tgt_touch, notional);
        } else {
            self.pending_entry = Some(PendingTrack01Entry {
                side,
                arrive_at_ms: now_ms.saturating_add(delay),
                requested_notional_usd: notional,
            });
        }
    }

    pub(super) fn schedule_or_exit(
        &mut self,
        now_ms: u64,
        tgt_touch: LeadLagTouch,
        tgt_obs: FeedObservation,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
        action: LeadLagAction,
    ) -> LeadLagAction {
        if self.pending_exit.is_some() || self.pending_entry.is_some() {
            return LeadLagAction::Idle;
        }
        if self.open_pos.is_none() {
            self.engine.clear_position();
            return LeadLagAction::Idle;
        }
        if tgt_obs == FeedObservation::Fresh && tgt_touch.valid() {
            let delay = self.cfg.strategy.taker_delay_ms;
            if delay == 0 {
                if self.exit_with_l1_cap(tgt_touch, tgt_bid_sz, tgt_ask_sz) {
                    self.engine.notify_exit_filled();
                }
            } else {
                self.pending_exit = Some(PendingTrack01Exit {
                    arrive_at_ms: now_ms.saturating_add(delay),
                });
            }
            action
        } else {
            self.blocks += 1;
            LeadLagAction::Blocked(crate::strategy::lead_lag_taker::LeadLagBlock::StaleTarget)
        }
    }
}
