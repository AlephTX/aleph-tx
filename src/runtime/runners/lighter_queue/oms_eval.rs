use super::*;

const DEFENSE_MARKOUT_DECAY_TAU_MS: f64 = 60_000.0;

fn decayed_markout_bps(raw_ewma: f64, last_fill_ms: u64, now_ms: u64) -> f64 {
    if last_fill_ms == 0 || !raw_ewma.is_finite() {
        return 0.0;
    }
    let dt_ms = now_ms.saturating_sub(last_fill_ms) as f64;
    raw_ewma * (-dt_ms / DEFENSE_MARKOUT_DECAY_TAU_MS).exp()
}

impl LighterQueueOms {
    pub fn set_session_start_ms(&mut self, start_ms: u64) {
        self.session_start_ms = start_ms;
    }

    pub(super) fn record_seen_trade_id(&mut self, trade_id: i64) {
        if trade_id > 0 && self.seen_trade_ids.insert(trade_id) {
            self.seen_trade_order.push_back(trade_id);
            while self.seen_trade_order.len() > MAX_SEEN_TRADE_IDS {
                if let Some(old) = self.seen_trade_order.pop_front() {
                    self.seen_trade_ids.remove(&old);
                }
            }
        }
    }

    pub(super) fn record_session_coi(&mut self, coi: i64) {
        if coi > 0 && self.session_cois.insert(coi) {
            self.session_coi_order.push_back(coi);
            while self.session_coi_order.len() > MAX_SEEN_TRADE_IDS {
                if let Some(old) = self.session_coi_order.pop_front() {
                    self.session_cois.remove(&old);
                }
            }
        }
    }

    /// Seed historical `trade_id`s from the initial WS `subscribed/*` trade history snapshot
    /// on a verified flat start so prior-session fills are never replayed as live PnL/markout.
    pub fn seed_historical_trade_ids(&mut self, trade_ids: impl IntoIterator<Item = i64>) {
        for tid in trade_ids {
            self.record_seen_trade_id(tid);
        }
    }

    /// Update a reference venue BBO and immediately evaluate `LeadVenueCancelShield`.
    /// Shields both `Resting` and `PlacePending` opening orders on the cancel lane.
    #[allow(clippy::too_many_arguments)]
    pub fn on_reference_bbo(
        &mut self,
        exchange_id: u8,
        bid: f64,
        bid_sz: f64,
        ask: f64,
        ask_sz: f64,
        recv_ms: u64,
        now_ms: u64,
    ) -> Vec<OmsCommand> {
        if !bid.is_finite()
            || !ask.is_finite()
            || !bid_sz.is_finite()
            || !ask_sz.is_finite()
            || bid <= 0.0
            || ask <= bid
            || bid_sz <= 0.0
            || ask_sz <= 0.0
            || recv_ms > now_ms.saturating_add(self.max_venue_clock_skew_ms)
        {
            return Vec::new();
        }
        let Some(slot_idx) = self
            .ref_slots
            .iter()
            .position(|s| s.exchange_id == exchange_id)
        else {
            return Vec::new();
        };
        let sample = (recv_ms, bid, ask, bid_sz, ask_sz);
        if self.ref_slots[slot_idx].last_touch == Some(sample) {
            return Vec::new();
        }
        self.ref_slots[slot_idx].last_touch = Some(sample);
        self.ref_slots[slot_idx].book = Some(ReferenceBookUpdate {
            venue_id: self.ref_slots[slot_idx].venue_id.clone(),
            bid,
            ask,
            received_at_ms: recv_ms,
        });

        let Some(shield) = self.lead_shield else {
            return Vec::new();
        };
        let scfg = shield.cfg();
        let Some(obs) = self.ref_slots[slot_idx]
            .anchor
            .observe(now_ms, bid, ask, bid_sz, ask_sz, &scfg)
        else {
            return Vec::new();
        };
        let Some(target_bbo) = self.fresh_target_bbo(now_ms) else {
            return Vec::new();
        };
        let (drop_bid, rise_ask) = shield.evaluate_anchor_action(
            &mut self.ref_slots[slot_idx].anchor,
            &self.empty_sweeps,
            &self.empty_sweeps,
            target_bbo,
            now_ms,
            Some(obs),
        );
        let mut cmds = Vec::new();
        if drop_bid
            && let Some((coi, order_index, false)) = self.bid_slot.active_order_for_cancel(now_ms)
        {
            self.counters.shield_cancels += 1;
            cmds.push(OmsCommand::CancelOrder {
                coi,
                order_index,
                side: QuoteSide::Bid,
                reason: "lead_cancel_shield_bid",
            });
        }
        if rise_ask
            && let Some((coi, order_index, false)) = self.ask_slot.active_order_for_cancel(now_ms)
        {
            self.counters.shield_cancels += 1;
            cmds.push(OmsCommand::CancelOrder {
                coi,
                order_index,
                side: QuoteSide::Ask,
                reason: "lead_cancel_shield_ask",
            });
        }
        cmds
    }

    /// Authoritative position reconciliation from Lighter WS/REST `PositionEvidence`.
    /// When no orders or IOCs are in flight, checks for unaccounted drift and adopts venue truth.
    pub fn reconcile_venue_position(&mut self, venue_pos: f64, now_ms: u64) {
        if !venue_pos.is_finite() {
            return;
        }
        let dust = self.arm.dust_tolerance();
        let diff = (venue_pos - self.pos_qty).abs();
        if diff > dust * 2.0 && !self.has_pending_inflight() {
            self.counters.reconcile_drifts += 1;
            let prev_pos = self.pos_qty;
            self.pos_qty = if venue_pos.abs() <= dust {
                0.0
            } else {
                venue_pos
            };
            if self.pos_qty == 0.0 {
                self.avg_entry_price = 0.0;
                self.inventory_since_ms = None;
            } else {
                let flipped = prev_pos.abs() > dust && prev_pos.signum() != self.pos_qty.signum();
                if (self.avg_entry_price <= 0.0 || flipped)
                    && let Some(mid) = self.last_target_mid()
                {
                    self.avg_entry_price = mid;
                }
                if flipped {
                    self.inventory_since_ms = Some(now_ms);
                } else {
                    self.inventory_since_ms.get_or_insert(now_ms);
                }
            }
            self.reconcile_drift_blocked = false;
        } else {
            self.reconcile_drift_blocked = diff > dust * 2.0;
        }
    }

    /// Mature any pending 1s / 5s realized markout observations at `now_ms`.
    pub fn mature_markouts(&mut self, now_ms: u64) -> Vec<MaturedMarkoutEvent> {
        let Some(mid) = self.last_target_mid() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut remaining = VecDeque::with_capacity(self.pending_markouts.len());
        while let Some(sample) = self.pending_markouts.pop_front() {
            if now_ms >= sample.fill_ts_ms.saturating_add(sample.horizon_ms) {
                let sign = match sample.side {
                    QuoteSide::Bid => 1.0,
                    QuoteSide::Ask => -1.0,
                };
                let markout_bps = sign * ((mid - sample.fill_price) / sample.fill_price) * 1e4;
                out.push(MaturedMarkoutEvent {
                    trade_id: sample.trade_id,
                    side: match sample.side {
                        QuoteSide::Bid => "bid",
                        QuoteSide::Ask => "ask",
                    },
                    fill_price: sample.fill_price,
                    fill_qty: sample.fill_qty,
                    horizon_ms: sample.horizon_ms,
                    fill_ts_ms: sample.fill_ts_ms,
                    eval_ts_ms: now_ms,
                    eval_mid: mid,
                    markout_bps,
                });
            } else {
                remaining.push_back(sample);
            }
        }
        self.pending_markouts = remaining;
        out
    }

    /// Return stack-allocated own resting / pending-cancel quotes eligible for public L2 stripping.
    /// Excludes unconfirmed `PlacePending` orders (including cancels sent before resting ack).
    pub fn own_strippable_quotes(
        &self,
    ) -> ([crate::runtime::own_order_book::OwnOrderQuote; 2], usize) {
        use crate::runtime::own_order_book::{OwnOrderBookState, OwnOrderQuote};
        use aleph_exec::OmsSide;
        use rust_decimal::Decimal;

        let tick = Decimal::new(1, u32::from(self.arm.price_decimals));
        let dummy = OwnOrderQuote {
            side: OmsSide::Buy,
            price: Decimal::ZERO,
            remaining_qty: Decimal::ZERO,
            state: OwnOrderBookState::Terminal,
        };
        let mut out = [dummy; 2];
        let mut len = 0_usize;
        for (side, slot) in [
            (OmsSide::Buy, &self.bid_slot),
            (OmsSide::Sell, &self.ask_slot),
        ] {
            let (price, rem, state) = match *slot {
                SideSlot::Resting {
                    price,
                    qty,
                    filled_qty,
                    ..
                } => (
                    price,
                    (qty - filled_qty).max(0.0),
                    OwnOrderBookState::Resting,
                ),
                SideSlot::CancelPending {
                    price,
                    qty,
                    filled_qty,
                    was_place_pending: false,
                    ..
                } => (
                    price,
                    (qty - filled_qty).max(0.0),
                    OwnOrderBookState::PendingCancel,
                ),
                _ => continue,
            };
            if rem <= self.arm.dust_tolerance() {
                continue;
            }
            if tick > Decimal::ZERO
                && let (Some(px_raw), Some(qty_dec)) = (
                    Decimal::from_f64_retain(price),
                    Decimal::from_f64_retain(rem),
                )
                && let Some(px_q) = px_raw
                    .checked_div(tick)
                    .map(|d| d.round())
                    .and_then(|d| d.checked_mul(tick))
                && px_q > Decimal::ZERO
                && qty_dec > Decimal::ZERO
            {
                out[len] = OwnOrderQuote {
                    side,
                    price: px_q,
                    remaining_qty: qty_dec,
                    state,
                };
                len += 1;
            }
        }
        (out, len)
    }

    /// Return cancel commands for all currently active (`Resting` or `PlacePending`) orders whose
    /// cancel retry backoff has elapsed at `now_ms`.
    pub fn cancel_all_active_cmds(&self, reason: &'static str, now_ms: u64) -> Vec<OmsCommand> {
        let mut cmds = Vec::new();
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let Some((coi, order_index, _)) = self.slot_ref(side).active_order_for_cancel(now_ms)
            {
                cmds.push(OmsCommand::CancelOrder {
                    coi,
                    order_index,
                    side,
                    reason,
                });
            }
        }
        cmds
    }

    /// Main deterministic tick evaluation on target book update or periodic heartbeat.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_tick(
        &mut self,
        target: TargetBookPoll,
        now_ms: u64,
        entry_blocked_external: bool,
        daily_loss_utilization: f64,
        budget_cooldown_active: bool,
        budget_halted: bool,
    ) -> Vec<OmsCommand> {
        self.counters.ticks += 1;
        if now_ms < self.last_tick_ms {
            self.halted_reason = Some("clock_regression");
            let mut cmds = self.cancel_all_active_cmds("clock_regression", now_ms);
            cmds.push(OmsCommand::Halt {
                reason: "clock_regression",
            });
            return cmds;
        }
        let first_tick_ms = *self.first_tick_ms.get_or_insert(now_ms);
        self.last_tick_ms = now_ms;

        let (active_target, feed_gap_ms) = match target {
            TargetBookPoll::InvalidOrCrossed => {
                self.last_target_book = None;
                self.counters.stale_book_cancels += 1;
                return self.cancel_all_active_cmds("invalid_target_book", now_ms);
            }
            TargetBookPoll::Valid(b) => {
                let forward_skewed =
                    b.received_at_ms > now_ms.saturating_add(self.max_venue_clock_skew_ms);
                if !b.is_valid() || forward_skewed {
                    self.last_target_book = None;
                    self.counters.stale_book_cancels += 1;
                    return self.cancel_all_active_cmds("invalid_target_book", now_ms);
                }
                let gap = if self.last_distinct_target_recv_ms == 0 {
                    0
                } else if b.received_at_ms > self.last_distinct_target_recv_ms {
                    b.received_at_ms
                        .saturating_sub(self.last_distinct_target_recv_ms)
                } else {
                    now_ms.saturating_sub(self.last_distinct_target_recv_ms)
                };
                if b.received_at_ms > self.last_distinct_target_recv_ms {
                    self.last_distinct_target_recv_ms = b.received_at_ms;
                }
                self.last_target_recv_ms = b.received_at_ms;
                self.last_target_book = Some(b.clone());
                let fresh = (now_ms.saturating_sub(b.received_at_ms)
                    <= self.arm.strategy.max_book_age_ms)
                    .then_some(b);
                (fresh, gap)
            }
            TargetBookPoll::Empty => {
                let gap = if self.last_distinct_target_recv_ms == 0 {
                    0
                } else {
                    now_ms.saturating_sub(self.last_distinct_target_recv_ms)
                };
                (None, gap)
            }
        };

        let target_age_ms = if self.last_target_recv_ms == 0 {
            now_ms.saturating_sub(first_tick_ms)
        } else {
            now_ms.saturating_sub(self.last_target_recv_ms)
        };

        // Evaluate strategy engine first when a fresh target book is available so DefenseFsm
        // observes same-tick volatility, lead-gap, and matured markout telemetry.
        let raw_actions = if active_target.is_some() {
            let mut resting_quotes = Vec::with_capacity(2);
            for side in [QuoteSide::Bid, QuoteSide::Ask] {
                if let SideSlot::Resting {
                    coi,
                    price,
                    qty,
                    filled_qty,
                    placed_at_ms,
                    ..
                } = *self.slot_ref(side)
                {
                    let rem = (qty - filled_qty).max(0.0);
                    if rem > self.arm.dust_tolerance() {
                        resting_quotes.push(RestingQuote {
                            client_id: coi.to_string(),
                            side,
                            price,
                            qty: rem,
                            level_idx: 0,
                            placed_at_ms,
                        });
                    }
                }
            }
            let refs: Vec<ReferenceBookUpdate> = self
                .ref_slots
                .iter()
                .filter_map(|s| s.book.clone())
                .collect();
            let inv = InventoryState {
                target_qty: self.pos_qty,
                external_net_qty: 0.0,
                inventory_since_ms: self.inventory_since_ms,
                realized_pnl_usd: self.realized_pnl_usd,
                unrealized_pnl_usd: self.unrealized_pnl_usd(),
            };
            self.engine
                .evaluate(active_target.as_ref(), &refs, &resting_quotes, inv, now_ms)
        } else {
            Vec::new()
        };

        let telem = self.engine.telemetry();
        let vol_base = self
            .arm
            .strategy
            .quiet_regime_max_entry_vol_bps
            .filter(|&v| v > 0.0)
            .unwrap_or_else(|| self.arm.strategy.lead_cancel_threshold_bps.max(1.0));
        let vol_shock_ratio = if telem.sigma_bps_per_sqrt_s.is_finite() {
            (telem.sigma_bps_per_sqrt_s / vol_base).max(0.0)
        } else {
            0.0
        };

        let snapshot = DefenseTelemetrySnapshot {
            now_ms,
            feed_staleness_ms: target_age_ms.min(600_000),
            feed_gap_ms: feed_gap_ms.min(60_000),
            vol_shock_ratio,
            trailing_bid_markout_bps: decayed_markout_bps(
                telem.bid_markout_ewma_bps,
                self.last_bid_fill_ms,
                now_ms,
            ),
            trailing_ask_markout_bps: decayed_markout_bps(
                telem.ask_markout_ewma_bps,
                self.last_ask_fill_ms,
                now_ms,
            ),
            oracle_divergence_bps: telem.lead_gap_bps.abs(),
            daily_loss_utilization,
            budget_cooldown_active,
            budget_halted,
            clock_regressed_externally: false,
        };
        let def_tx = self.defense.evaluate(&snapshot);
        if def_tx.current_state.is_halted() {
            self.halted_reason = Some("defense_fsm_halt");
            let mut cmds = self.cancel_all_active_cmds("defense_fsm_halt", now_ms);
            cmds.push(OmsCommand::Halt {
                reason: "defense_fsm_halt",
            });
            return cmds;
        }

        if active_target.is_none() {
            let cmds = self.cancel_all_active_cmds("stale_target_book", now_ms);
            if !cmds.is_empty() {
                self.counters.stale_book_cancels += 1;
            }
            return cmds;
        }

        let mut cancels = Vec::new();
        let mut requested_ioc = None;
        let mut places = Vec::new();
        let mut halt_cmd = None;

        for act in raw_actions {
            match act {
                MmAction::Keep { .. } | MmAction::HedgeIoc { .. } => {}
                MmAction::Halt { reason } => {
                    self.halted_reason = Some(reason);
                    halt_cmd = Some(OmsCommand::Halt { reason });
                }
                MmAction::Cancel {
                    client_id,
                    side,
                    reason,
                } => {
                    if let Ok(coi) = client_id.parse::<i64>()
                        && let Some((slot_coi, order_index, _)) =
                            self.slot_ref(side).active_order_for_cancel(now_ms)
                        && slot_coi == coi
                    {
                        cancels.push(OmsCommand::CancelOrder {
                            coi,
                            order_index,
                            side,
                            reason,
                        });
                    }
                }
                MmAction::ReduceOnlyIoc {
                    side,
                    limit_price,
                    qty,
                    reason,
                } => {
                    requested_ioc = Some((side, limit_price, qty, reason));
                }
                MmAction::PlaceAlo {
                    side,
                    price,
                    qty,
                    reduce_only,
                    ..
                } => {
                    if !self.slot_ref(side).is_empty() {
                        continue;
                    }
                    let is_opening = !reduce_only;
                    if is_opening {
                        if entry_blocked_external || self.reconcile_drift_blocked {
                            continue;
                        }
                        let def_side = match side {
                            QuoteSide::Bid => DefenseSide::Buy,
                            QuoteSide::Ask => DefenseSide::Sell,
                        };
                        if !self
                            .defense
                            .permits_intent(OrderIntentClass::RiskIncreasingEntry, Some(def_side))
                        {
                            self.counters.defense_blocked_entries += 1;
                            continue;
                        }
                    } else if now_ms < self.reduce_only_alo_blocked_until_ms {
                        continue;
                    }
                    let def_side = match side {
                        QuoteSide::Bid => DefenseSide::Buy,
                        QuoteSide::Ask => DefenseSide::Sell,
                    };
                    // Apply Caution size scaling as a ceiling against unscaled clip notional so
                    // DefenseFsm Caution and engine markout_shield never double-compound below min_base.
                    let scaled_qty = if is_opening {
                        let scale = self.defense.entry_size_scale(Some(def_side));
                        if scale < 1.0 {
                            let cap = active_target
                                .as_ref()
                                .and_then(VenueBookUpdate::mid)
                                .map(|m| (self.arm.strategy.quote_notional_usd / m) * scale)
                                .unwrap_or(qty * scale);
                            quantize_down(qty.min(cap), self.arm.lot_size())
                        } else {
                            quantize_down(qty, self.arm.lot_size())
                        }
                    } else {
                        let base_q = quantize_down(qty, self.arm.lot_size());
                        let max_reduce_pos = match side {
                            QuoteSide::Bid if self.pos_qty < -self.arm.dust_tolerance() => {
                                quantize_down(self.pos_qty.abs(), self.arm.lot_size())
                            }
                            QuoteSide::Ask if self.pos_qty > self.arm.dust_tolerance() => {
                                quantize_down(self.pos_qty, self.arm.lot_size())
                            }
                            _ => 0.0,
                        };
                        if max_reduce_pos > base_q + self.arm.dust_tolerance() {
                            let rem = max_reduce_pos - base_q;
                            if rem + 1e-12 < self.arm.min_base_amount
                                || rem * price + 1e-9 < self.arm.min_quote_amount
                            {
                                max_reduce_pos
                            } else {
                                base_q
                            }
                        } else {
                            base_q
                        }
                    };
                    if !self.validate_place_alo(
                        side,
                        price,
                        scaled_qty,
                        reduce_only,
                        active_target.as_ref(),
                    ) {
                        continue;
                    }
                    places.push(OmsCommand::PlaceAlo {
                        side,
                        price,
                        qty: scaled_qty,
                        reduce_only,
                    });
                }
            }
        }

        // Escalate held sub-minimum residuals to ReduceOnlyIoc once max_inventory_hold_ms elapses,
        // because Lighter rejects post-only reduce_only ALO below min_base/min_quote while allowing IOC.
        let expired = self.arm.strategy.max_inventory_hold_ms > 0
            && self.pos_qty.abs() > self.arm.dust_tolerance()
            && self.inventory_since_ms.is_some_and(|s| {
                now_ms.saturating_sub(s) >= self.arm.strategy.max_inventory_hold_ms
            });
        if halt_cmd.is_none()
            && self.halted_reason.is_none()
            && requested_ioc.is_none()
            && expired
            && let Some(book) = active_target.as_ref()
            && let (Some((best_bid, _)), Some((best_ask, _)), Some(mid)) =
                (book.best_bid(), book.best_ask(), book.mid())
        {
            let abs_pos = quantize_down(self.pos_qty.abs(), self.arm.lot_size());
            if abs_pos >= self.arm.lot_size()
                && (abs_pos + 1e-12 < self.arm.min_base_amount
                    || abs_pos * mid + 1e-9 < self.arm.min_quote_amount
                    || (self.pos_qty < 0.0
                        && abs_pos * best_bid + 1e-9 < self.arm.min_quote_amount))
            {
                let slip = self.arm.ioc_slippage_bps / 1e4;
                let tick = self.arm.tick_size();
                let (side, limit) = if self.pos_qty > 0.0 {
                    (
                        QuoteSide::Ask,
                        ((best_bid * (1.0 - slip)) / tick).floor() * tick,
                    )
                } else {
                    (
                        QuoteSide::Bid,
                        ((best_ask * (1.0 + slip)) / tick).ceil() * tick,
                    )
                };
                requested_ioc = Some((side, limit, abs_pos, "sub_min_residual_timeout"));
            }
        }

        // A price move across min_quote can switch the source of the exit.
        // Both sources must wait for both maker slots, including pending cancels.
        let mut ioc = None;
        if requested_ioc.is_some()
            || self.inflight_ioc.is_some()
            || (expired && now_ms < self.next_ioc_allowed_ms)
        {
            places.clear();
            let reason = requested_ioc.map_or("await_reduce_only_ioc", |(_, _, _, reason)| reason);
            cancels = self.cancel_all_active_cmds(reason, now_ms);
            if let Some((side, limit_price, qty, _)) = requested_ioc
                && !self.has_any_order()
                && now_ms >= self.next_ioc_allowed_ms
                && limit_price.is_finite()
                && limit_price > 0.0
            {
                let max_reduce = match side {
                    QuoteSide::Bid if self.pos_qty < -self.arm.dust_tolerance() => {
                        self.pos_qty.abs()
                    }
                    QuoteSide::Ask if self.pos_qty > self.arm.dust_tolerance() => self.pos_qty,
                    _ => 0.0,
                };
                let qty = quantize_down(qty.min(max_reduce), self.arm.lot_size());
                if qty >= self.arm.lot_size() {
                    self.counters.ioc_flattens += 1;
                    ioc = Some(OmsCommand::PlaceReduceOnlyIoc {
                        side,
                        limit_price,
                        qty,
                        reason,
                    });
                }
            }
        }

        // Pull active (`Resting` or `PlacePending`) OPENING quotes whenever external entry block,
        // reconcile drift, or DefenseFsm blocks that side.
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let def_side = match side {
                QuoteSide::Bid => DefenseSide::Buy,
                QuoteSide::Ask => DefenseSide::Sell,
            };
            let defense_blocks_side = !self
                .defense
                .permits_intent(OrderIntentClass::RiskIncreasingEntry, Some(def_side));
            if (entry_blocked_external || self.reconcile_drift_blocked || defense_blocks_side)
                && let Some((coi, order_index, false)) =
                    self.slot_ref(side).active_order_for_cancel(now_ms)
                && !cancels
                    .iter()
                    .any(|c| matches!(c, OmsCommand::CancelOrder { coi: cc, .. } if *cc == coi))
            {
                cancels.push(OmsCommand::CancelOrder {
                    coi,
                    order_index,
                    side,
                    reason: if defense_blocks_side {
                        "defense_entry_blocked"
                    } else {
                        "external_entry_blocked"
                    },
                });
            }
        }

        let mut ordered = Vec::with_capacity(cancels.len() + places.len() + 2);
        ordered.extend(cancels);
        ordered.extend(ioc);
        ordered.extend(places);
        if let Some(h) = halt_cmd {
            ordered.push(h);
        }
        ordered
    }

    fn validate_place_alo(
        &mut self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        reduce_only: bool,
        target: Option<&VenueBookUpdate>,
    ) -> bool {
        let Some(book) = target else {
            return false;
        };
        let (Some((best_bid, _)), Some((best_ask, _)), Some(mid)) =
            (book.best_bid(), book.best_ask(), book.mid())
        else {
            return false;
        };
        if !price.is_finite() || price <= 0.0 || !qty.is_finite() || qty <= 0.0 {
            return false;
        }
        let crosses = match side {
            QuoteSide::Bid => price >= best_ask,
            QuoteSide::Ask => price <= best_bid,
        };
        if crosses {
            return false;
        }
        let dev_bps = ((price - mid).abs() / mid) * 1e4;
        if dev_bps > self.max_price_band_bps {
            self.counters.price_band_blocked_entries += 1;
            return false;
        }
        let notional = price * qty;
        if qty + 1e-12 < self.arm.min_base_amount || notional + 1e-9 < self.arm.min_quote_amount {
            return false;
        }
        if reduce_only {
            if qty + 1e-12 < self.arm.lot_size() {
                return false;
            }
            let max_reduce = match side {
                QuoteSide::Bid if self.pos_qty < -self.arm.dust_tolerance() => self.pos_qty.abs(),
                QuoteSide::Ask if self.pos_qty > self.arm.dust_tolerance() => self.pos_qty,
                _ => 0.0,
            };
            if qty > max_reduce + self.arm.dust_tolerance() {
                self.counters.exposure_blocked_entries += 1;
                return false;
            }
            return true;
        }
        let max_base = self.arm.strategy.max_position_notional_usd / mid;
        let worst_pos = match side {
            QuoteSide::Bid => self.pos_qty + self.bid_slot.remaining_qty() + qty,
            QuoteSide::Ask => -(self.pos_qty - self.ask_slot.remaining_qty() - qty),
        };
        if worst_pos > max_base + self.arm.dust_tolerance() {
            self.counters.exposure_blocked_entries += 1;
            return false;
        }
        true
    }
}
