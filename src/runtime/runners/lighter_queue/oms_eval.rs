use super::*;

impl LighterQueueOms {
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

    /// Return cancel commands for all currently resting orders (used on halt / stale book / shutdown).
    pub fn cancel_all_resting_cmds(&self, reason: &'static str) -> Vec<OmsCommand> {
        let mut cmds = Vec::new();
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            if let SideSlot::Resting {
                coi, order_index, ..
            } = *self.slot_ref(side)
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
        target: Option<VenueBookUpdate>,
        now_ms: u64,
        entry_blocked_external: bool,
        daily_loss_utilization: f64,
        budget_cooldown_active: bool,
        budget_halted: bool,
    ) -> Vec<OmsCommand> {
        self.counters.ticks += 1;
        if now_ms < self.last_tick_ms {
            self.halted_reason = Some("clock_regression");
            let mut cmds = self.cancel_all_resting_cmds("clock_regression");
            cmds.push(OmsCommand::Halt {
                reason: "clock_regression",
            });
            return cmds;
        }
        let feed_gap_ms = if self.last_tick_ms == 0 {
            0
        } else {
            now_ms.saturating_sub(self.last_tick_ms)
        };
        self.last_tick_ms = now_ms;

        if let Some(ref b) = target
            && b.is_valid()
        {
            self.last_target_recv_ms = b.received_at_ms;
            self.last_target_book = Some(b.clone());
        } else if target.is_none() {
            // Keep last_target_book for staleness calculation, but pass None if stale.
        } else {
            self.counters.stale_book_cancels += 1;
            return self.cancel_all_resting_cmds("invalid_target_book");
        }

        let target_age_ms = if self.last_target_recv_ms == 0 {
            u64::MAX
        } else {
            now_ms.saturating_sub(self.last_target_recv_ms)
        };
        let active_target = self
            .last_target_book
            .as_ref()
            .filter(|b| {
                b.is_valid()
                    && now_ms.saturating_sub(b.received_at_ms) <= self.arm.strategy.max_book_age_ms
            })
            .cloned();

        let telem = self.engine.telemetry();
        let snapshot = DefenseTelemetrySnapshot {
            now_ms,
            feed_staleness_ms: target_age_ms.min(60_000),
            feed_gap_ms: feed_gap_ms.min(60_000),
            vol_shock_ratio: 1.0,
            trailing_bid_markout_bps: telem.bid_markout_ewma_bps,
            trailing_ask_markout_bps: telem.ask_markout_ewma_bps,
            oracle_divergence_bps: telem.lead_gap_bps.abs(),
            daily_loss_utilization,
            budget_cooldown_active,
            budget_halted,
            clock_regressed_externally: false,
        };
        let def_tx = self.defense.evaluate(&snapshot);
        if def_tx.current_state.is_halted() {
            self.halted_reason = Some("defense_fsm_halt");
            let mut cmds = self.cancel_all_resting_cmds("defense_fsm_halt");
            cmds.push(OmsCommand::Halt {
                reason: "defense_fsm_halt",
            });
            return cmds;
        }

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

        let raw_actions =
            self.engine
                .evaluate(active_target.as_ref(), &refs, &resting_quotes, inv, now_ms);

        let mut cancels = Vec::new();
        let mut iocs = Vec::new();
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
                        && let SideSlot::Resting {
                            coi: slot_coi,
                            order_index,
                            ..
                        } = *self.slot_ref(side)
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
                    let max_reduce = match side {
                        QuoteSide::Bid if self.pos_qty < -self.arm.dust_tolerance() => {
                            self.pos_qty.abs()
                        }
                        QuoteSide::Ask if self.pos_qty > self.arm.dust_tolerance() => self.pos_qty,
                        _ => 0.0,
                    };
                    let q = quantize_down(qty.min(max_reduce), self.arm.lot_size());
                    if q >= self.arm.lot_size() && limit_price.is_finite() && limit_price > 0.0 {
                        self.counters.ioc_flattens += 1;
                        iocs.push(OmsCommand::PlaceReduceOnlyIoc {
                            side,
                            limit_price,
                            qty: q,
                            reason,
                        });
                    }
                }
                MmAction::PlaceAlo {
                    side,
                    price,
                    qty,
                    reduce_only,
                    ..
                } => {
                    // Never double-place on an occupied / in-flight side slot.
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
                    }
                    let def_side = match side {
                        QuoteSide::Bid => DefenseSide::Buy,
                        QuoteSide::Ask => DefenseSide::Sell,
                    };
                    let scale = if is_opening {
                        self.defense.entry_size_scale(Some(def_side))
                    } else {
                        1.0
                    };
                    let scaled_qty = quantize_down(qty * scale, self.arm.lot_size());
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

        // Pull resting OPENING quotes whenever external entry block, reconcile drift, or DefenseFsm blocks that side.
        for side in [QuoteSide::Bid, QuoteSide::Ask] {
            let def_side = match side {
                QuoteSide::Bid => DefenseSide::Buy,
                QuoteSide::Ask => DefenseSide::Sell,
            };
            let defense_blocks_side = !self
                .defense
                .permits_intent(OrderIntentClass::RiskIncreasingEntry, Some(def_side));
            if (entry_blocked_external || self.reconcile_drift_blocked || defense_blocks_side)
                && let SideSlot::Resting {
                    coi,
                    order_index,
                    reduce_only: false,
                    ..
                } = *self.slot_ref(side)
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

        let mut ordered = Vec::with_capacity(cancels.len() + iocs.len() + places.len() + 1);
        ordered.extend(cancels);
        ordered.extend(iocs);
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
        // Strictly non-crossing for PostOnly.
        let crosses = match side {
            QuoteSide::Bid => price >= best_ask,
            QuoteSide::Ask => price <= best_bid,
        };
        if crosses {
            return false;
        }
        // Fat-finger price band around target mid.
        let dev_bps = ((price - mid).abs() / mid) * 1e4;
        if dev_bps > self.max_price_band_bps {
            self.counters.price_band_blocked_entries += 1;
            return false;
        }
        // Venue minimum base & quote size checks (reduce_only must still obey exchange min_base).
        let notional = price * qty;
        if qty + 1e-12 < self.arm.min_base_amount
            || (!reduce_only && notional + 1e-9 < self.arm.min_quote_amount)
        {
            return false;
        }
        if reduce_only {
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
        // Worst-case directional exposure cap for opening orders.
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
