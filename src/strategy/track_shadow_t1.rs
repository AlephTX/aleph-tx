use super::t1_ledger::{
    EntrySignalParams, ExitSliceParams, Track01ExitKind, Track01LedgerEvent, Track01LedgerRecorder,
    side_label,
};
use super::*;
use crate::strategy::lead_lag_taker::LeadLagExitMode;

#[derive(Debug, Clone, Copy)]
pub(super) struct TargetBookFrame {
    pub(super) now_ms: u64,
    pub(super) touch: LeadLagTouch,
    pub(super) obs: FeedObservation,
    pub(super) bid_sz: f64,
    pub(super) ask_sz: f64,
    pub(super) tape_event_index: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct EnterOrderParams {
    pub(super) side: LeadLagSide,
    pub(super) tgt_touch: LeadLagTouch,
    pub(super) notional: f64,
    pub(super) now_ms: u64,
    pub(super) intent_id: u64,
    pub(super) signal_tape_event_index: usize,
    pub(super) fill_tape_event_index: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LedgerEnterCtx<'a> {
    pub(super) frame: TargetBookFrame,
    pub(super) ref_mid: f64,
    pub(super) ref_obs: FeedObservation,
    pub(super) risk_scale: f64,
    pub(super) halted: bool,
    pub(super) self_symbol_id: u16,
    pub(super) peers_snapshot: Option<&'a [(u16, SectorPeerSample)]>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingTrack01Entry {
    pub(super) side: LeadLagSide,
    pub(super) arrive_at_ms: u64,
    pub(super) requested_notional_usd: f64,
    pub(super) intent_id: u64,
    pub(super) signal_tape_event_index: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PendingTrack01Exit {
    pub(super) arrive_at_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct PassiveExitOrder {
    limit_price: f64,
    arrives_at_ms: u64,
    last_recv_ms: Option<u64>,
    cancel_effective_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
enum PassiveExitState {
    #[default]
    Unquoted,
    Working(PassiveExitOrder),
    Done,
}

#[derive(Default)]
pub(super) struct Track01PassiveExit {
    state: PassiveExitState,
    report: Track01PassiveExitReport,
}

pub(super) struct LedgerExit<'a> {
    pub(super) kind: Track01ExitKind,
    pub(super) mid: f64,
    pub(super) now_ms: u64,
    pub(super) tape_event_index: usize,
    pub(super) ledger: Option<&'a mut Track01LedgerRecorder>,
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

    pub(super) fn record_terminal_residual(
        &self,
        tape_event_index: usize,
        rec: &mut Track01LedgerRecorder,
    ) {
        let Some(pos) = self.open_pos else {
            return;
        };
        let mark_exit_px = self
            .last_tgt_touch
            .map_or(pos.entry_px, |t| match pos.side {
                LeadLagSide::Long => t.bid,
                LeadLagSide::Short => t.ask,
            });
        rec.write_event(&Track01LedgerEvent::TerminalResidual {
            intent_id: pos.intent_id,
            signal_tape_event_index: pos.signal_tape_event_index,
            tape_event_index,
            symbol_id: self.cfg.symbol_id,
            symbol: self.cfg.symbol.clone(),
            side: side_label(pos.side),
            remaining_qty: pos.qty,
            mark_exit_px,
            unamortized_entry_fee_usd: pos.entry_fee_usd,
            open_mtm_usd: self.open_mtm_usd(),
        });
    }

    pub(super) fn enter(
        &mut self,
        p: EnterOrderParams,
        ledger: Option<&mut Track01LedgerRecorder>,
    ) {
        let entry_px = match p.side {
            LeadLagSide::Long => p.tgt_touch.ask,
            LeadLagSide::Short => p.tgt_touch.bid,
        };
        let entry_mid = p.tgt_touch.mid();
        let qty = p.notional / entry_px;
        let entry_fee = p.notional * self.cfg.taker_fee_bps * 1e-4;
        self.realized_pnl_usd -= entry_fee;
        self.total_fees_usd += entry_fee;
        self.traded_notional_usd += p.notional;
        self.engine.update_entry_tgt_mid(entry_mid);
        self.markouts
            .record_fill(matches!(p.side, LeadLagSide::Long), entry_px, p.now_ms);
        self.passive_exit.state = PassiveExitState::Unquoted;
        self.open_pos = Some(OpenShadowPos {
            side: p.side,
            qty,
            entry_px,
            entry_mid,
            notional_usd: p.notional,
            entry_fee_usd: entry_fee,
            cumulative_net_pnl_usd: 0.0,
            intent_id: p.intent_id,
            signal_tape_event_index: p.signal_tape_event_index,
        });
        if let Some(rec) = ledger {
            rec.write_event(&Track01LedgerEvent::EntryFill {
                intent_id: p.intent_id,
                signal_tape_event_index: p.signal_tape_event_index,
                fill_tape_event_index: p.fill_tape_event_index,
                symbol_id: self.cfg.symbol_id,
                symbol: self.cfg.symbol.clone(),
                side: side_label(p.side),
                fill_ms: p.now_ms,
                entry_px,
                entry_mid,
                filled_qty: qty,
                filled_notional_usd: p.notional,
                entry_fee_usd: entry_fee,
            });
        }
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
        f: TargetBookFrame,
        mut ledger: Option<&mut Track01LedgerRecorder>,
    ) {
        if let Some(pe) = self.pending_entry
            && f.now_ms >= pe.arrive_at_ms
        {
            self.pending_entry = None;
            let buy_aggressor = matches!(pe.side, LeadLagSide::Long);
            let avail_qty = self.book_consumption.available_qty(
                f.touch,
                f.bid_sz,
                f.ask_sz,
                buy_aggressor,
                self.cfg.max_l1_depth_fraction,
            );
            let entry_px = if buy_aggressor {
                f.touch.ask
            } else {
                f.touch.bid
            };
            let entry_l1_usd = if entry_px.is_finite() && entry_px > 0.0 {
                avail_qty * entry_px
            } else {
                0.0
            };
            let fill_notional = pe.requested_notional_usd.min(entry_l1_usd);
            // Already-admitted in-flight entries remain live on the exchange if the session
            // subsequently halts other arms; only new entry admissions check `session_halted`.
            if f.obs == FeedObservation::Fresh
                && f.touch.valid()
                && entry_l1_usd.is_finite()
                && entry_l1_usd > 0.0
                && fill_notional.is_finite()
                && fill_notional > 0.0
            {
                self.book_consumption.consume(
                    f.touch,
                    f.bid_sz,
                    f.ask_sz,
                    buy_aggressor,
                    fill_notional / entry_px,
                );
                self.enter(
                    EnterOrderParams {
                        side: pe.side,
                        tgt_touch: f.touch,
                        notional: fill_notional,
                        now_ms: f.now_ms,
                        intent_id: pe.intent_id,
                        signal_tape_event_index: pe.signal_tape_event_index,
                        fill_tape_event_index: f.tape_event_index,
                    },
                    ledger.as_deref_mut(),
                );
            } else {
                if let Some(rec) = ledger.as_deref_mut() {
                    let reason = if f.obs != FeedObservation::Fresh || !f.touch.valid() {
                        "stale_target_on_arrival"
                    } else {
                        "insufficient_l1_depth_on_arrival"
                    };
                    rec.write_event(&Track01LedgerEvent::EntrySkipped {
                        intent_id: pe.intent_id,
                        signal_tape_event_index: pe.signal_tape_event_index,
                        tape_event_index: f.tape_event_index,
                        symbol_id: self.cfg.symbol_id,
                        symbol: self.cfg.symbol.clone(),
                        side: side_label(pe.side),
                        now_ms: f.now_ms,
                        reason,
                    });
                }
                self.engine.clear_position();
                self.skips += 1;
            }
        }
        if let Some(px) = self.pending_exit
            && f.now_ms >= px.arrive_at_ms
        {
            self.pending_exit = None;
            if f.obs == FeedObservation::Fresh && f.touch.valid() {
                if self.exit_with_l1_cap(f, ledger) {
                    self.engine.notify_exit_filled();
                }
            } else if self.open_pos.is_none() {
                self.engine.clear_position();
            } else {
                self.blocks += 1;
            }
        }
    }

    pub(super) fn has_pending_exit(&self) -> bool {
        self.pending_exit.is_some()
            || matches!(self.passive_exit.state, PassiveExitState::Working(_))
    }

    pub(super) fn passive_exit_report(&self) -> Option<Track01PassiveExitReport> {
        matches!(
            self.cfg.strategy.exit_mode,
            LeadLagExitMode::PassiveTouchThenTaker { .. }
        )
        .then_some(Track01PassiveExitReport {
            fill_model: "receipt_clock_bbo_trade_through",
            ..self.passive_exit.report
        })
    }

    pub(super) fn quote_passive_exit(
        &mut self,
        now_ms: u64,
        side: LeadLagSide,
        touch: LeadLagTouch,
        target_obs: FeedObservation,
    ) {
        let Some(config) = self.cfg.passive_exit else {
            return;
        };
        if target_obs != FeedObservation::Fresh
            || !matches!(self.passive_exit.state, PassiveExitState::Unquoted)
            || self.open_pos.is_none_or(|pos| pos.side != side)
        {
            return;
        }
        // A fresh receipt at dispatch supplies the admission book for a zero-delay order.
        let last_recv_ms =
            (config.maker_delay_ms == 0 && touch.recv_ms == now_ms).then_some(now_ms);
        self.passive_exit.state = PassiveExitState::Working(PassiveExitOrder {
            limit_price: match side {
                LeadLagSide::Long => touch.ask,
                LeadLagSide::Short => touch.bid,
            },
            arrives_at_ms: now_ms.saturating_add(config.maker_delay_ms),
            last_recv_ms,
            cancel_effective_ms: None,
        });
        self.passive_exit.report.requests += 1;
        self.passive_exit.report.admitted += u64::from(last_recv_ms.is_some());
    }

    fn cancel_passive_exit(&mut self, now_ms: u64, cancel_delay_ms: u64) {
        let PassiveExitState::Working(order) = &mut self.passive_exit.state else {
            return;
        };
        if order.cancel_effective_ms.is_none() {
            order.cancel_effective_ms = Some(now_ms.saturating_add(cancel_delay_ms));
            self.passive_exit.report.cancels += u64::from(order.last_recv_ms.is_some());
        }
        if order
            .cancel_effective_ms
            .is_some_and(|effective_ms| now_ms >= effective_ms)
        {
            self.passive_exit.state = PassiveExitState::Done;
        }
    }

    pub(super) fn settle_passive_exit(
        &mut self,
        f: TargetBookFrame,
        draining: bool,
        ledger: Option<&mut Track01LedgerRecorder>,
    ) {
        let Some(config) = self.cfg.passive_exit else {
            return;
        };
        if draining
            || self
                .engine
                .exit_due_ms()
                .is_some_and(|due_ms| f.now_ms >= due_ms)
        {
            self.cancel_passive_exit(f.now_ms, config.cancel_delay_ms);
        }
        let PassiveExitState::Working(mut order) = self.passive_exit.state else {
            return;
        };
        if order
            .cancel_effective_ms
            .is_some_and(|effective_ms| f.now_ms >= effective_ms)
        {
            self.passive_exit.state = PassiveExitState::Done;
            return;
        }
        let Some(pos) = self.open_pos else {
            self.passive_exit.state = PassiveExitState::Done;
            return;
        };
        if f.obs != FeedObservation::Fresh
            || f.touch.recv_ms < order.arrives_at_ms
            || order
                .last_recv_ms
                .is_some_and(|last| f.touch.recv_ms <= last)
        {
            return;
        }
        let (opposite_price, buy_exit) = match pos.side {
            LeadLagSide::Long => (f.touch.bid, false),
            LeadLagSide::Short => (f.touch.ask, true),
        };
        let through_price = pos.side.sign() * (opposite_price - order.limit_price);
        let awaiting_admission = order.last_recv_ms.is_none();
        order.last_recv_ms = Some(f.touch.recv_ms);
        self.passive_exit.state = PassiveExitState::Working(order);
        if awaiting_admission {
            if through_price >= 0.0 {
                self.passive_exit.state = PassiveExitState::Done;
                self.passive_exit.report.rejected_marketable += 1;
            } else {
                self.passive_exit.report.admitted += 1;
                self.passive_exit.report.cancels += u64::from(order.cancel_effective_ms.is_some());
            }
            return;
        }
        if through_price <= 0.0 {
            return;
        }
        // One fresh, strictly through BBO can consume opposing displayed depth once.
        let available_qty = self.book_consumption.available_qty(
            f.touch,
            f.bid_sz,
            f.ask_sz,
            buy_exit,
            self.cfg.max_l1_depth_fraction,
        );
        let fill_qty = available_qty.min(pos.qty);
        if fill_qty <= 1e-12 {
            return;
        }
        self.book_consumption
            .consume(f.touch, f.bid_sz, f.ask_sz, buy_exit, fill_qty);
        let notional = fill_qty * order.limit_price;
        self.passive_exit.report.fill_events += 1;
        self.passive_exit.report.cancel_in_flight_fill_events +=
            u64::from(order.cancel_effective_ms.is_some());
        self.passive_exit.report.maker_filled_notional_usd += notional;
        self.passive_exit.report.maker_fees_usd += notional * config.maker_fee_bps * 1e-4;
        if self.book_exit(
            fill_qty,
            order.limit_price,
            config.maker_fee_bps,
            LedgerExit {
                kind: Track01ExitKind::PassiveMaker,
                mid: f.touch.mid(),
                now_ms: f.now_ms,
                tape_event_index: f.tape_event_index,
                ledger,
            },
        ) {
            self.passive_exit.state = PassiveExitState::Done;
            self.engine.notify_passive_exit_filled();
        }
    }

    fn exit_with_l1_cap(
        &mut self,
        f: TargetBookFrame,
        ledger: Option<&mut Track01LedgerRecorder>,
    ) -> bool {
        let Some(pos) = self.open_pos else {
            return true;
        };
        let (exit_px, buy_aggressor) = match pos.side {
            LeadLagSide::Long => (f.touch.bid, false),
            LeadLagSide::Short => (f.touch.ask, true),
        };
        let avail_qty = self.book_consumption.available_qty(
            f.touch,
            f.bid_sz,
            f.ask_sz,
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
            self.blocks += 1;
            return false;
        }
        let exec_qty = (max_exit_usd / exit_px).min(pos.qty);
        if exec_qty <= 1e-12 {
            self.blocks += 1;
            return false;
        }
        self.book_consumption
            .consume(f.touch, f.bid_sz, f.ask_sz, buy_aggressor, exec_qty);
        let kind = if matches!(
            self.cfg.strategy.exit_mode,
            LeadLagExitMode::PassiveTouchThenTaker { .. }
        ) {
            Track01ExitKind::PassiveFallbackIoc
        } else {
            Track01ExitKind::Ioc
        };
        self.book_exit(
            exec_qty,
            exit_px,
            self.cfg.taker_fee_bps,
            LedgerExit {
                kind,
                mid: f.touch.mid(),
                now_ms: f.now_ms,
                tape_event_index: f.tape_event_index,
                ledger,
            },
        )
    }

    fn book_exit(
        &mut self,
        requested_qty: f64,
        exit_px: f64,
        fee_bps: f64,
        ctx: LedgerExit<'_>,
    ) -> bool {
        let Some(mut pos) = self.open_pos.take() else {
            return true;
        };
        let exec_qty = requested_qty.min(pos.qty);
        let frac = (exec_qty / pos.qty).clamp(0.0, 1.0);
        let exit_notional = exec_qty * exit_px;
        let exit_fee = exit_notional * fee_bps * 1e-4;
        let entry_fee_share = pos.entry_fee_usd * frac;
        let gross_pnl = pos.side.sign() * (exit_px - pos.entry_px) * exec_qty;
        let net_trade_pnl = gross_pnl - entry_fee_share - exit_fee;
        self.realized_pnl_usd += gross_pnl - exit_fee;
        self.total_fees_usd += exit_fee;
        self.traded_notional_usd += exit_notional;
        pos.cumulative_net_pnl_usd += net_trade_pnl;
        let rem_qty = pos.qty - exec_qty;
        let closed_round_trip = rem_qty <= 1e-12;
        if let Some(rec) = ctx.ledger {
            rec.record_exit_slice(ExitSliceParams {
                intent_id: pos.intent_id,
                signal_tape_event_index: pos.signal_tape_event_index,
                exit_tape_event_index: ctx.tape_event_index,
                symbol_id: self.cfg.symbol_id,
                symbol: &self.cfg.symbol,
                side: pos.side,
                exit_kind: ctx.kind,
                exit_ms: ctx.now_ms,
                exit_px,
                exit_mid: ctx.mid,
                entry_px: pos.entry_px,
                entry_mid: pos.entry_mid,
                exec_qty,
                exit_notional_usd: exit_notional,
                entry_fee_share_usd: entry_fee_share,
                exit_fee_usd: exit_fee,
                net_slice_pnl_usd: net_trade_pnl,
                closed_round_trip,
            });
        }
        if !closed_round_trip {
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

    pub(super) fn handle_enter_action(
        &mut self,
        side: LeadLagSide,
        action: LeadLagAction,
        ctx: LedgerEnterCtx<'_>,
        mut ledger: Option<&mut Track01LedgerRecorder>,
    ) -> LeadLagAction {
        let f = ctx.frame;
        let alpha_blocked = self
            .alpha_gate
            .as_mut()
            .and_then(|g| g.evaluate_entry_by_symbol(ctx.peers_snapshot, ctx.self_symbol_id))
            .is_some();
        if alpha_blocked {
            if let Some(rec) = ledger.as_deref_mut() {
                rec.record_entry_signal(EntrySignalParams {
                    tape_event_index: f.tape_event_index,
                    symbol_id: self.cfg.symbol_id,
                    symbol: &self.cfg.symbol,
                    side,
                    now_ms: f.now_ms,
                    ref_mid: ctx.ref_mid,
                    tgt_touch: f.touch,
                    requested_notional_usd: 0.0,
                    admitted: false,
                    reason: Some("alpha_gate"),
                });
            }
            self.engine.clear_position();
            self.blocks += 1;
            return LeadLagAction::Idle;
        }
        let def_side = match side {
            LeadLagSide::Long => DefenseSide::Buy,
            LeadLagSide::Short => DefenseSide::Sell,
        };
        let defense_scale = self.defense.as_ref().map_or(1.0, |fsm| {
            if fsm.permits_intent(OrderIntentClass::RiskIncreasingEntry, Some(def_side)) {
                fsm.entry_size_scale(Some(def_side))
            } else {
                0.0
            }
        });
        let entry_l1_usd = self.available_l1_usd(
            f.touch,
            f.bid_sz,
            f.ask_sz,
            matches!(side, LeadLagSide::Long),
        );
        let notional = self.cfg.clip_usd.min(entry_l1_usd) * ctx.risk_scale * defense_scale;
        if defense_scale <= 0.0
            || ctx.halted
            || ctx.ref_obs != FeedObservation::Fresh
            || f.obs != FeedObservation::Fresh
            || !f.touch.valid()
            || !entry_l1_usd.is_finite()
            || entry_l1_usd <= 0.0
            || !notional.is_finite()
            || notional <= 0.0
        {
            if let Some(rec) = ledger.as_deref_mut() {
                let reason = if defense_scale <= 0.0 {
                    "defense_blocked"
                } else if ctx.halted {
                    "halted"
                } else if ctx.ref_obs != FeedObservation::Fresh {
                    "stale_ref"
                } else if f.obs != FeedObservation::Fresh || !f.touch.valid() {
                    "stale_target"
                } else {
                    "insufficient_l1_depth"
                };
                rec.record_entry_signal(EntrySignalParams {
                    tape_event_index: f.tape_event_index,
                    symbol_id: self.cfg.symbol_id,
                    symbol: &self.cfg.symbol,
                    side,
                    now_ms: f.now_ms,
                    ref_mid: ctx.ref_mid,
                    tgt_touch: f.touch,
                    requested_notional_usd: 0.0,
                    admitted: false,
                    reason: Some(reason),
                });
            }
            if defense_scale <= 0.0 {
                self.defense_blocked_entries += 1;
            }
            self.engine.clear_position();
            self.skips += 1;
            return LeadLagAction::Idle;
        }
        let intent_id = ledger.as_deref_mut().map_or(0, |rec| {
            rec.record_entry_signal(EntrySignalParams {
                tape_event_index: f.tape_event_index,
                symbol_id: self.cfg.symbol_id,
                symbol: &self.cfg.symbol,
                side,
                now_ms: f.now_ms,
                ref_mid: ctx.ref_mid,
                tgt_touch: f.touch,
                requested_notional_usd: notional,
                admitted: true,
                reason: None,
            })
        });
        let delay = self.cfg.strategy.taker_delay_ms;
        if delay == 0 {
            let buy_aggressor = matches!(side, LeadLagSide::Long);
            let px = if buy_aggressor {
                f.touch.ask
            } else {
                f.touch.bid
            };
            if px.is_finite() && px > 0.0 {
                self.book_consumption.consume(
                    f.touch,
                    f.bid_sz,
                    f.ask_sz,
                    buy_aggressor,
                    notional / px,
                );
            }
            self.enter(
                EnterOrderParams {
                    side,
                    tgt_touch: f.touch,
                    notional,
                    now_ms: f.now_ms,
                    intent_id,
                    signal_tape_event_index: f.tape_event_index,
                    fill_tape_event_index: f.tape_event_index,
                },
                ledger,
            );
        } else {
            self.pending_entry = Some(PendingTrack01Entry {
                side,
                arrive_at_ms: f.now_ms.saturating_add(delay),
                requested_notional_usd: notional,
                intent_id,
                signal_tape_event_index: f.tape_event_index,
            });
        }
        action
    }

    pub(super) fn schedule_or_exit(
        &mut self,
        f: TargetBookFrame,
        action: LeadLagAction,
        ledger: Option<&mut Track01LedgerRecorder>,
    ) -> LeadLagAction {
        if let Some(config) = self.cfg.passive_exit {
            self.cancel_passive_exit(f.now_ms, config.cancel_delay_ms);
        }
        if self.has_pending_exit() || self.pending_entry.is_some() {
            return LeadLagAction::Idle;
        }
        if self.open_pos.is_none() {
            self.engine.clear_position();
            return LeadLagAction::Idle;
        }
        if f.obs == FeedObservation::Fresh && f.touch.valid() {
            let delay = self.cfg.strategy.taker_delay_ms;
            if delay == 0 {
                if self.exit_with_l1_cap(f, ledger) {
                    self.engine.notify_exit_filled();
                }
            } else {
                self.pending_exit = Some(PendingTrack01Exit {
                    arrive_at_ms: f.now_ms.saturating_add(delay),
                });
            }
            action
        } else {
            self.blocks += 1;
            LeadLagAction::Blocked(crate::strategy::lead_lag_taker::LeadLagBlock::StaleTarget)
        }
    }
}

#[cfg(test)]
#[path = "track_shadow_t1_passive_tests.rs"]
mod passive_tests;

#[cfg(test)]
#[path = "track_shadow_t1_tests.rs"]
mod drain_tests;
