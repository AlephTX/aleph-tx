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
        session_halted: bool,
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
            if !session_halted
                && tgt_obs == FeedObservation::Fresh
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
                self.exit(tgt_touch);
                self.engine.notify_exit_filled();
            } else if self.open_pos.is_none() {
                self.engine.clear_position();
            } else {
                self.blocks += 1;
            }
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
                self.exit(tgt_touch);
                self.engine.notify_exit_filled();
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
