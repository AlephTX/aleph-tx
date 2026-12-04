use super::*;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Track01BookConsumption {
    recv_ms: u64,
    bid_bits: u64,
    ask_bits: u64,
    bid_sz_bits: u64,
    ask_sz_bits: u64,
    bid_consumed_qty: f64,
    ask_consumed_qty: f64,
}

impl Track01BookConsumption {
    fn sync_snapshot(&mut self, touch: LeadLagTouch, bid_sz: f64, ask_sz: f64) {
        let sig = (
            touch.recv_ms,
            touch.bid.to_bits(),
            touch.ask.to_bits(),
            bid_sz.to_bits(),
            ask_sz.to_bits(),
        );
        let cur = (
            self.recv_ms,
            self.bid_bits,
            self.ask_bits,
            self.bid_sz_bits,
            self.ask_sz_bits,
        );
        if sig != cur {
            (
                self.recv_ms,
                self.bid_bits,
                self.ask_bits,
                self.bid_sz_bits,
                self.ask_sz_bits,
            ) = sig;
            self.bid_consumed_qty = 0.0;
            self.ask_consumed_qty = 0.0;
        }
    }

    pub(super) fn available_qty(
        &mut self,
        touch: LeadLagTouch,
        bid_sz: f64,
        ask_sz: f64,
        buy_aggressor: bool,
        max_frac: f64,
    ) -> f64 {
        self.sync_snapshot(touch, bid_sz, ask_sz);
        let (raw_sz, consumed) = if buy_aggressor {
            (ask_sz, self.ask_consumed_qty)
        } else {
            (bid_sz, self.bid_consumed_qty)
        };
        if !(raw_sz.is_finite() && raw_sz > 0.0 && max_frac.is_finite() && max_frac > 0.0) {
            return 0.0;
        }
        (max_frac * raw_sz - consumed).max(0.0)
    }

    pub(super) fn consume(
        &mut self,
        touch: LeadLagTouch,
        bid_sz: f64,
        ask_sz: f64,
        buy_aggressor: bool,
        qty: f64,
    ) {
        self.sync_snapshot(touch, bid_sz, ask_sz);
        if !(qty.is_finite() && qty > 0.0) {
            return;
        }
        if buy_aggressor {
            self.ask_consumed_qty += qty;
        } else {
            self.bid_consumed_qty += qty;
        }
    }
}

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
    pub fn open_mtm_usd(&self) -> f64 {
        let (Some(pos), Some(touch)) = (self.open_pos, self.last_tgt_touch) else {
            return 0.0;
        };
        let exit_px = match pos.side {
            LeadLagSide::Long => touch.bid,
            LeadLagSide::Short => touch.ask,
        };
        pos.side.sign() * (exit_px - pos.entry_px) * pos.qty
    }

    pub(super) fn enter(&mut self, side: LeadLagSide, tgt_touch: LeadLagTouch, notional: f64) {
        let entry_px = match side {
            LeadLagSide::Long => tgt_touch.ask,
            LeadLagSide::Short => tgt_touch.bid,
        };
        let qty = notional / entry_px;
        let entry_fee = notional * self.cfg.taker_fee_bps * 1e-4;
        self.realized_pnl_usd -= entry_fee;
        self.total_fees_usd += entry_fee;
        self.traded_notional_usd += notional;
        self.engine.update_entry_tgt_mid(tgt_touch.mid());
        self.open_pos = Some(OpenShadowPos {
            side,
            qty,
            entry_px,
            notional_usd: notional,
            entry_fee_usd: entry_fee,
            cumulative_net_pnl_usd: 0.0,
        });
    }

    pub(super) fn available_l1_usd(
        &mut self,
        touch: LeadLagTouch,
        bid_sz: f64,
        ask_sz: f64,
        buy_aggressor: bool,
    ) -> f64 {
        let px = if buy_aggressor { touch.ask } else { touch.bid };
        let qty = self.book_consumption.available_qty(
            touch,
            bid_sz,
            ask_sz,
            buy_aggressor,
            self.cfg.max_l1_depth_fraction,
        );
        if px.is_finite() && px > 0.0 {
            qty * px
        } else {
            0.0
        }
    }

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
            let buy_aggressor = matches!(pe.side, LeadLagSide::Long);
            let avail_qty = self.book_consumption.available_qty(
                tgt_touch,
                tgt_bid_sz,
                tgt_ask_sz,
                buy_aggressor,
                self.cfg.max_l1_depth_fraction,
            );
            let entry_px = if buy_aggressor {
                tgt_touch.ask
            } else {
                tgt_touch.bid
            };
            let entry_l1_usd = if entry_px.is_finite() && entry_px > 0.0 {
                avail_qty * entry_px
            } else {
                0.0
            };
            let fill_notional = pe.requested_notional_usd.min(entry_l1_usd);
            // Already-admitted in-flight entries remain live on the exchange if the session
            // subsequently halts other arms; only new entry admissions check `session_halted`.
            if tgt_obs == FeedObservation::Fresh
                && tgt_touch.valid()
                && entry_l1_usd.is_finite()
                && entry_l1_usd > 0.0
                && fill_notional.is_finite()
                && fill_notional > 0.0
            {
                self.book_consumption.consume(
                    tgt_touch,
                    tgt_bid_sz,
                    tgt_ask_sz,
                    buy_aggressor,
                    fill_notional / entry_px,
                );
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
        let (exit_px, buy_aggressor) = match pos.side {
            LeadLagSide::Long => (tgt_touch.bid, false),
            LeadLagSide::Short => (tgt_touch.ask, true),
        };
        let avail_qty = self.book_consumption.available_qty(
            tgt_touch,
            tgt_bid_sz,
            tgt_ask_sz,
            buy_aggressor,
            self.cfg.max_l1_depth_fraction,
        );
        let max_exit_usd = if exit_px.is_finite() && exit_px > 0.0 {
            avail_qty * exit_px
        } else {
            0.0
        };
        let full_exit_usd = pos.qty * exit_px;
        if !(exit_px.is_finite()
            && exit_px > 0.0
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
        self.book_consumption
            .consume(tgt_touch, tgt_bid_sz, tgt_ask_sz, buy_aggressor, exec_qty);
        let frac = (exec_qty / pos.qty).clamp(0.0, 1.0);
        let exit_notional = exec_qty * exit_px;
        let exit_fee = exit_notional * self.cfg.taker_fee_bps * 1e-4;
        let entry_fee_share = pos.entry_fee_usd * frac;
        let gross_pnl = pos.side.sign() * (exit_px - pos.entry_px) * exec_qty;
        let net_trade_pnl = gross_pnl - entry_fee_share - exit_fee;
        self.realized_pnl_usd += gross_pnl - exit_fee;
        self.total_fees_usd += exit_fee;
        self.traded_notional_usd += exit_notional;
        pos.cumulative_net_pnl_usd += net_trade_pnl;
        let rem_qty = pos.qty - exec_qty;
        if rem_qty > 1e-12 {
            pos.qty = rem_qty;
            pos.notional_usd = (pos.notional_usd * (1.0 - frac)).max(0.0);
            pos.entry_fee_usd = (pos.entry_fee_usd - entry_fee_share).max(0.0);
            self.open_pos = Some(pos);
            false
        } else {
            // Count complete round-trip exits, not individual partial exit slices.
            self.trades += 1;
            if pos.cumulative_net_pnl_usd > 0.0 {
                self.wins += 1;
            }
            true
        }
    }

    pub(super) fn schedule_or_enter(
        &mut self,
        now_ms: u64,
        side: LeadLagSide,
        tgt_touch: LeadLagTouch,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
        notional: f64,
    ) {
        let delay = self.cfg.strategy.taker_delay_ms;
        if delay == 0 {
            let buy_aggressor = matches!(side, LeadLagSide::Long);
            let px = if buy_aggressor {
                tgt_touch.ask
            } else {
                tgt_touch.bid
            };
            if px.is_finite() && px > 0.0 {
                self.book_consumption.consume(
                    tgt_touch,
                    tgt_bid_sz,
                    tgt_ask_sz,
                    buy_aggressor,
                    notional / px,
                );
            }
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
