use super::*;
use crate::strategy::lead_lag_taker::LeadLagExitMode;

/// Target-venue execution assumptions for a passive Track 01 shadow exit.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Track01PassiveExitConfig {
    /// Time from shadow order request to modeled venue admission.
    pub maker_delay_ms: u64,
    /// Time from shadow cancel request to modeled venue effectiveness.
    pub cancel_delay_ms: u64,
    /// Fee on maker-filled notional in basis points. A negative value is a rebate.
    pub maker_fee_bps: f64,
}

/// Passive exit execution diagnostics for one arm.
///
/// Receipt-clock BBO replay approximates arrival and requires a subsequent strict
/// trade-through. A fresh quote first observed after cancel effectiveness cannot
/// backfill an exit. Venue event ordering and queue position are unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Track01PassiveExitReport {
    /// Model identifier for the timing and fill evidence used in this report.
    pub fill_model: &'static str,
    pub requests: u64,
    pub admitted: u64,
    pub rejected_marketable: u64,
    pub cancels: u64,
    pub fill_events: u64,
    pub cancel_in_flight_fill_events: u64,
    pub maker_filled_notional_usd: f64,
    pub maker_fees_usd: f64,
}

impl Track01ShadowConfig {
    /// Validate capital, loss limits, allowlist membership, unique symbol IDs, and arm strategies.
    pub fn validate(&self) -> Result<()> {
        if let Some(window) = self.replay_window {
            ensure!(
                window.decision_end_ms > 0 && window.drain_end_ms > window.decision_end_ms,
                "Track 01 replay requires 0 < decision_end_ms < drain_end_ms"
            );
        }
        if let Some(ref defense_cfg) = self.defense {
            defense_cfg.validate()?;
        }
        ensure!(
            self.capital_usd.is_finite() && self.capital_usd > 0.0,
            "capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be finite and in (0, 1)"
        );
        ensure!(
            !self.allowlisted_symbols.is_empty(),
            "allowlisted_symbols must be non-empty"
        );
        for sym in &self.allowlisted_symbols {
            ensure!(
                !sym.trim().is_empty(),
                "allowlisted_symbols must not contain blank entries"
            );
        }
        ensure!(!self.arms.is_empty(), "arms must be non-empty");

        let mut seen_symbol_ids = HashSet::with_capacity(self.arms.len());
        for arm in &self.arms {
            ensure!(
                !arm.symbol.trim().is_empty(),
                "arm.symbol must be non-empty"
            );
            ensure!(
                self.allowlisted_symbols.iter().any(|s| s == &arm.symbol),
                "arm symbol '{}' is not in allowlisted_symbols",
                arm.symbol
            );
            ensure!(
                seen_symbol_ids.insert(arm.symbol_id),
                "duplicate arm symbol_id {}",
                arm.symbol_id
            );
            ensure!(
                arm.ref_exchange_id != arm.tgt_exchange_id,
                "arm '{}' ref_exchange_id and tgt_exchange_id must differ",
                arm.symbol
            );
            if let Some(confirm_id) = arm.confirm_ref_exchange_id {
                ensure!(
                    confirm_id != arm.tgt_exchange_id && confirm_id != arm.ref_exchange_id,
                    "arm '{}' confirm_ref_exchange_id must differ from ref_exchange_id and tgt_exchange_id",
                    arm.symbol
                );
            }
            ensure!(
                arm.clip_usd.is_finite() && arm.clip_usd > 0.0,
                "arm '{}' clip_usd must be finite and > 0",
                arm.symbol
            );
            ensure!(
                arm.max_l1_depth_fraction.is_finite()
                    && arm.max_l1_depth_fraction > 0.0
                    && arm.max_l1_depth_fraction <= 1.0,
                "arm '{}' max_l1_depth_fraction must be in (0, 1]",
                arm.symbol
            );
            ensure!(
                arm.taker_fee_bps.is_finite() && arm.taker_fee_bps >= 0.0,
                "arm '{}' taker_fee_bps must be finite and >= 0",
                arm.symbol
            );
            if matches!(
                arm.strategy.exit_mode,
                LeadLagExitMode::PassiveTouchThenTaker { .. }
            ) {
                ensure!(
                    arm.passive_exit
                        .is_some_and(|passive| passive.maker_fee_bps.is_finite()),
                    "arm '{}' passive exit requires explicit maker/cancel delays and a finite maker fee",
                    arm.symbol
                );
            }
            arm.strategy.validate()?;
        }
        Ok(())
    }
}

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

    pub(super) fn enter(
        &mut self,
        side: LeadLagSide,
        tgt_touch: LeadLagTouch,
        notional: f64,
        now_ms: u64,
    ) {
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
        self.markouts
            .record_fill(matches!(side, LeadLagSide::Long), entry_px, now_ms);
        self.passive_exit.state = PassiveExitState::Unquoted;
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
                self.enter(pe.side, tgt_touch, fill_notional, now_ms);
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
        now_ms: u64,
        touch: LeadLagTouch,
        target_obs: FeedObservation,
        bid_sz: f64,
        ask_sz: f64,
        draining: bool,
    ) {
        let Some(config) = self.cfg.passive_exit else {
            return;
        };
        if draining
            || self
                .engine
                .exit_due_ms()
                .is_some_and(|due_ms| now_ms >= due_ms)
        {
            self.cancel_passive_exit(now_ms, config.cancel_delay_ms);
        }
        let PassiveExitState::Working(mut order) = self.passive_exit.state else {
            return;
        };
        if order
            .cancel_effective_ms
            .is_some_and(|effective_ms| now_ms >= effective_ms)
        {
            self.passive_exit.state = PassiveExitState::Done;
            return;
        }
        let Some(pos) = self.open_pos else {
            self.passive_exit.state = PassiveExitState::Done;
            return;
        };
        if target_obs != FeedObservation::Fresh
            || touch.recv_ms < order.arrives_at_ms
            || order.last_recv_ms.is_some_and(|last| touch.recv_ms <= last)
        {
            return;
        }
        let (opposite_price, buy_exit) = match pos.side {
            LeadLagSide::Long => (touch.bid, false),
            LeadLagSide::Short => (touch.ask, true),
        };
        let through_price = pos.side.sign() * (opposite_price - order.limit_price);
        let awaiting_admission = order.last_recv_ms.is_none();
        order.last_recv_ms = Some(touch.recv_ms);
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
            touch,
            bid_sz,
            ask_sz,
            buy_exit,
            self.cfg.max_l1_depth_fraction,
        );
        let fill_qty = available_qty.min(pos.qty);
        if fill_qty <= 1e-12 {
            return;
        }
        self.book_consumption
            .consume(touch, bid_sz, ask_sz, buy_exit, fill_qty);
        let notional = fill_qty * order.limit_price;
        self.passive_exit.report.fill_events += 1;
        self.passive_exit.report.cancel_in_flight_fill_events +=
            u64::from(order.cancel_effective_ms.is_some());
        self.passive_exit.report.maker_filled_notional_usd += notional;
        self.passive_exit.report.maker_fees_usd += notional * config.maker_fee_bps * 1e-4;
        if self.book_exit(fill_qty, order.limit_price, config.maker_fee_bps) {
            self.passive_exit.state = PassiveExitState::Done;
            self.engine.notify_passive_exit_filled();
        }
    }

    fn exit_with_l1_cap(
        &mut self,
        tgt_touch: LeadLagTouch,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
    ) -> bool {
        let Some(pos) = self.open_pos else {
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
            self.blocks += 1;
            return false;
        }
        let exec_qty = if max_exit_usd < full_exit_usd {
            (max_exit_usd / exit_px).min(pos.qty)
        } else {
            pos.qty
        };
        if exec_qty <= 1e-12 {
            self.blocks += 1;
            return false;
        }
        self.book_consumption
            .consume(tgt_touch, tgt_bid_sz, tgt_ask_sz, buy_aggressor, exec_qty);
        self.book_exit(exec_qty, exit_px, self.cfg.taker_fee_bps)
    }

    fn book_exit(&mut self, requested_qty: f64, exit_px: f64, fee_bps: f64) -> bool {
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
            self.enter(side, tgt_touch, notional, now_ms);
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
        if let Some(config) = self.cfg.passive_exit {
            self.cancel_passive_exit(now_ms, config.cancel_delay_ms);
        }
        if self.has_pending_exit() || self.pending_entry.is_some() {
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

#[cfg(test)]
#[path = "track_shadow_t1_passive_tests.rs"]
mod passive_tests;

#[cfg(test)]
mod drain_tests {
    use super::super::tests::{ll_touch, step_t1, t1_cfg};
    use super::*;

    #[test]
    fn track01_window_finishes_admitted_order_and_exits_only_on_available_depth() {
        let mut cfg = t1_cfg();
        cfg.replay_window = Some(Track01ReplayWindow {
            decision_end_ms: 2_500,
            drain_end_ms: 3_350,
        });
        let mut session = Track01ShadowSession::new(cfg, 0).unwrap();
        let step = |session: &mut Track01ShadowSession, now, reference, bid_size| {
            step_t1(
                session,
                1002,
                now,
                (
                    ll_touch(reference - 0.01, reference + 0.01, now),
                    ll_touch(99.99, 100.01, now),
                ),
                (bid_size, 10.0),
                0,
            )
            .unwrap()
        };
        for now in (1_000..2_500).step_by(100) {
            step(&mut session, now, 100.0, 10.0);
        }
        assert!(!session.report().terminal_drain_verified);
        step(&mut session, 2_500, 100.10, 10.0);
        assert!(session.report().pending_entry_notional_usd > 0.0);
        step(&mut session, 2_700, 100.10, 0.0);
        assert!(session.report().pending_exit_notional_usd > 0.0);
        step(&mut session, 2_900, 100.10, 0.1);
        let partial = session.report();
        assert!(partial.open_notional_usd > 0.0);
        assert!(!partial.terminal_drain_verified);
        step(&mut session, 3_100, 100.10, 100.0);
        let closed = session.report();
        assert!(closed.terminal_drain_verified);
        assert_eq!(closed.trades, 1);
        step(&mut session, 3_350, 100.25, 100.0);
        assert_eq!(
            session.report().traded_notional_usd,
            closed.traded_notional_usd
        );
        assert_eq!(session.report().pending_entry_notional_usd, 0.0);
        assert_eq!(step(&mut session, 3_351, 99.70, 100.0), None);
    }

    #[test]
    fn track01_markout_horizon_uses_fill_now_ms_not_stale_quote_recv_ms() {
        let mut cfg = t1_cfg();
        cfg.arms[0].strategy.taker_delay_ms = 0;
        let mut session = Track01ShadowSession::new(cfg, 0).unwrap();
        let t0 = 1_795_564_800_000_u64;
        let day = utc_day_from_ms(t0);
        // Warm up across warmup_ms = 1_000ms.
        for off in (0..=1_100).step_by(100) {
            let now = t0 + off;
            let t = ll_touch(99.99, 100.01, now);
            step_t1(&mut session, 1002, now, (t, t), (10.0, 10.0), day).unwrap();
        }
        // Enter at `fill_ts = t0 + 1_600` while target quote `recv_ms = t0 + 1_100` (500ms older).
        let fill_ts = t0 + 1_600;
        let ref_jump = ll_touch(100.19, 100.21, fill_ts);
        let tgt_old_recv = ll_touch(99.99, 100.01, t0 + 1_100);
        step_t1(
            &mut session,
            1002,
            fill_ts,
            (ref_jump, tgt_old_recv),
            (10.0, 10.0),
            day,
        )
        .unwrap();
        assert!(session.report().arms[0].traded_notional_usd > 0.0);

        // At `t0 + 11_200` (10_100ms after `tgt.recv_ms`, but only 9_600ms after `fill_ts`), markout must NOT yet mature.
        let before_horizon = t0 + 11_200;
        let ref_mid = ll_touch(100.19, 100.21, before_horizon);
        let tgt_moved = ll_touch(100.19, 100.21, before_horizon);
        step_t1(
            &mut session,
            1002,
            before_horizon,
            (ref_mid, tgt_moved),
            (10.0, 10.0),
            day,
        )
        .unwrap();
        assert_eq!(session.arms[0].markouts.ewmas().0, 0.0);

        // After full 10_000ms from `fill_ts` (`t0 + 11_600`), positive markout matures cleanly.
        let at_horizon = fill_ts + 10_000;
        let ref_later = ll_touch(100.19, 100.21, at_horizon);
        let tgt_later = ll_touch(100.19, 100.21, at_horizon);
        step_t1(
            &mut session,
            1002,
            at_horizon,
            (ref_later, tgt_later),
            (10.0, 10.0),
            day,
        )
        .unwrap();
        assert!(session.arms[0].markouts.ewmas().0 > 1.0);
    }
}
