//! Track 02 time-limited primary-leg ALO for the same-kernel replay.
//!
//! An entry Leg 1 tagged `Alo` is rejected at arrival when it would cross. Otherwise it rests
//! and fills only on a strict trade-through (`ask < limit` for a buy, `bid > limit` for a sell),
//! at its own limit with the maker fee. The wait budget, an optional edge floor, and the drain
//! phase trigger a cancel. Strict crosses inside the cancel window still fill and are counted as
//! cancel-in-flight toxic fills. Hedge the cumulative fill once the primary order is terminal,
//! including fills received while cancellation is in flight.
//!
//! Venue lifetime is judged on the exchange clock (`source_ms`). The order reaches the venue at
//! `T_arr` and stops matching at the cancel-effective time `E`. Admission uses the last book with
//! `source_ms <= T_arr`. Fills come from books with `T_arr < source_ms <= E`, whenever they reach
//! the local clock. If no exchange evidence arrives by the existing primary freshness limit,
//! admission resolves as a stale-book rejection and a requested cancel eventually closes the
//! remaining order. Local cancel timers run while admission is unresolved. Rejected orders
//! discard the request, and accepted orders retain its original venue cancel boundary.
use super::*;
use crate::strategy::sequential_basis::{
    SequentialAction, SequentialLeg, SequentialLegTerminalInput, SequentialState,
};
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;

/// Fee-saving, missed-fill, and in-flight-toxicity attribution for passive entry Leg 1 orders.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PassiveLeg1Attribution {
    pub posted: u64,
    pub rejected_crossing: u64,
    pub rejected_stale_book: u64,
    pub filled_resting: u64,
    pub filled_in_cancel_window: u64,
    pub expired_unfilled: u64,
    pub edge_floor_cancels: u64,
    /// The optional edge guard also cancels when the hedge input cannot establish an edge.
    #[serde(default)]
    pub unavailable_hedge_cancels: u64,
    pub drain_cancels: u64,
    /// Accepted orders whose cancel timer fired before the public feed resolved admission.
    #[serde(default)]
    pub cancels_requested_before_admission: u64,
    pub maker_filled_notional_usd: f64,
    /// `maker_filled_notional_usd * (taker - maker)` for the Leg 1 venue.
    pub fee_saving_usd: f64,
    /// Limit-price notional of orders or remainders cancelled without a fill.
    pub missed_fill_notional_usd: f64,
    /// Signed `(mid - limit) * qty` for buys (mirrored for sells) at each passive fill.
    pub fill_markout_usd: f64,
    /// The `fill_markout_usd` share earned by fills inside the cancel window.
    pub toxic_fill_markout_usd: f64,
    /// Admissions decided after the arrival frame, once exchange time `T_arr` became observable.
    #[serde(default)]
    pub admission_resolved_late: u64,
    /// Orders rejected by the book at `T_arr` that the arrival-frame book would have admitted.
    #[serde(default)]
    pub admission_flipped_to_reject: u64,
    /// Orders admitted by the book at `T_arr` that the arrival-frame book would have rejected.
    #[serde(default)]
    pub admission_flipped_to_rest: u64,
    /// Fills with `source_ms <= E` that reached the local clock at or after `E`.
    #[serde(default)]
    pub fills_observed_after_cancel_effective: u64,
    /// Local ms from `E` to the terminal decision, summed and maximal. This delays the hedge.
    #[serde(default)]
    pub terminal_wait_after_cancel_ms_total: u64,
    #[serde(default)]
    pub terminal_wait_after_cancel_ms_max: u64,
    /// Cancels triggered immediately (after notification lag) on non-zero partial fills.
    #[serde(default)]
    pub partial_fill_cancels: u64,
    /// Total distinct-snapshot `queue_ahead_remaining` depletion steps (diagnostic).
    #[serde(default)]
    pub total_queue_depletion_events: u64,
    /// Subset where a distinct later `source_ms` book depleted `queue_ahead_remaining` again
    /// while continuously crossing (cross-frame `strict_cross_depth` diagnostic).
    #[serde(default)]
    pub cross_frame_queue_depletion_events: u64,
    #[serde(default)]
    pub exits_passive_maker: u64,
    #[serde(default)]
    pub exits_taker_ioc: u64,
}

pub(super) struct RestingLeg1 {
    pub(super) order: SameKernelPendingOrder,
    arrived_ms: u64,
    rest_until_ms: u64,
    cancel: Option<PassiveCancel>,
    filled: Decimal,
    fees_usd: f64,
    last_depth_consumed_snapshot: Option<(u64, u64)>,
    last_fill_local_ms: Option<u64>,
    queue_ahead_remaining: Decimal,
    pending_partial_cancel_at_ms: Option<u64>,
    terminal_notify_at_ms: Option<u64>,
    terminal_latched: bool,
    admitted: bool,
    arrival_frame_cross: bool,
    /// Whether the newest book with `source_ms <= arrived_ms` would cross the limit.
    pre_arrival_cross: bool,
    pre_arrival_source_ms: u64,
    /// Same-side queue depth sampled from the newest fresh book with `source_ms <= arrived_ms`.
    pre_arrival_queue_depth: Decimal,
    /// Whether `queue_ahead_remaining` has already been depleted on a crossing run.
    had_prior_queue_depletion: bool,
    /// A book with `source_ms > cancel_effective_ms` proved the venue stopped matching.
    cancel_observed: bool,
}

enum Admission {
    Waiting,
    Rejected(AdmissionRejection),
    Admitted,
}

enum AdmissionRejection {
    StaleBook,
    Crossing,
}

#[derive(Clone, Copy)]
enum CancelCause {
    Expired,
    EdgeFloor,
    HedgeUnavailable,
    Drain,
    ImminentFunding,
    PartialFill,
}

#[derive(Clone, Copy)]
struct PassiveCancel {
    requested_ms: u64,
    effective_ms: u64,
    cause: CancelCause,
}

impl ReplayLegBudget {
    fn record_observed_cancel(&mut self, at: u64, observed: u64) {
        let cancel = self
            .cancel_budget
            .as_mut()
            .unwrap_or(&mut self.create_budget);
        cancel.record_observed_replay_dispatch(at, observed, 1);
        match &mut self.rest_budget {
            Some(RestBudgetPool::SlidingWindow(b)) => {
                b.record_observed_replay_dispatch(at, observed, 1)
            }
            Some(RestBudgetPool::LighterStandard(b)) => {
                b.record_observed_replay_dispatch(at, observed, 1)
            }
            None => {}
        }
    }
}

impl SameKernelPendingOrder {
    pub(super) fn is_passive_leg1(&self) -> bool {
        self.time_in_force.is_post_only() && matches!(self.kind, SameKernelOrderKind::Leg1 { .. })
    }
}

/// Visible size strictly through `limit` on the opposite side; touch-equal levels do not count.
fn strict_cross_depth(book: &NormalizedLegBook, is_buy: bool, limit: Decimal) -> Decimal {
    effective_book_side_levels(book, is_buy)
        .into_iter()
        .filter(|&(px, _)| if is_buy { px < limit } else { px > limit })
        .map(|(_, sz)| sz)
        .sum()
}

/// Same-side visible size at or better than `limit` ahead of a newly resting ALO order.
fn same_side_queue_depth(book: &NormalizedLegBook, is_buy: bool, limit: Decimal) -> Decimal {
    effective_book_side_levels(book, !is_buy)
        .into_iter()
        .filter(|&(px, _)| if is_buy { px >= limit } else { px <= limit })
        .map(|(_, sz)| sz)
        .sum()
}

fn would_cross(book: &NormalizedLegBook, is_buy: bool, limit: Decimal) -> bool {
    if is_buy {
        limit >= book.ask_px
    } else {
        limit <= book.bid_px
    }
}

impl same_kernel::SameKernelSession<'_> {
    fn passive_stats(&mut self) -> &mut PassiveLeg1Attribution {
        self.st.passive_leg1.get_or_insert_with(Default::default)
    }

    /// Arrival of a passive entry Leg 1: reject it if it would cross, otherwise start resting.
    pub(super) fn arrive_passive_leg1(
        &mut self,
        frame: &BasisReplayFrame,
        order: SameKernelPendingOrder,
    ) -> Result<Option<SequentialAction>> {
        let now_ms = frame.now_ms;
        ensure!(
            order.leg == SequentialLeg::Entropy,
            "passive Leg 1 requires the primary venue"
        );
        let raw = &frame.primary;
        decision_clock::validate_arrival(self.cfg, &order, raw, now_ms)?;
        self.passive_stats().posted += 1;
        let wait_ms = self.cfg.track02_extensions.map_or(0, |e| {
            if matches!(order.kind, SameKernelOrderKind::Leg1 { is_entry: false }) {
                e.leg1_passive_exit_wait_ms
            } else {
                e.leg1_passive_wait_ms
            }
        });
        let fresh = book_fresh(raw, now_ms, self.cfg.core.max_primary_book_age_ms);
        let crosses = fresh && would_cross(raw, order.is_buy, order.limit_price);
        let init_queue_depth = if fresh {
            same_side_queue_depth(raw, order.is_buy, order.limit_price)
        } else {
            Decimal::ZERO
        };
        let mut rest = RestingLeg1 {
            order,
            arrived_ms: now_ms,
            rest_until_ms: now_ms.saturating_add(wait_ms),
            cancel: None,
            filled: Decimal::ZERO,
            fees_usd: 0.0,
            last_depth_consumed_snapshot: None,
            last_fill_local_ms: None,
            queue_ahead_remaining: Decimal::ZERO,
            pending_partial_cancel_at_ms: None,
            terminal_notify_at_ms: None,
            terminal_latched: false,
            admitted: false,
            arrival_frame_cross: crosses,
            pre_arrival_cross: crosses,
            pre_arrival_source_ms: if fresh { raw.source_ms } else { 0 },
            pre_arrival_queue_depth: init_queue_depth,
            had_prior_queue_depletion: false,
            cancel_observed: false,
        };
        match self.try_admit(frame, &mut rest) {
            Admission::Rejected(reason) => {
                return self.reject_admission(frame, &rest.order, reason).map(Some);
            }
            Admission::Admitted | Admission::Waiting => self.request_due_cancel(frame, &mut rest),
        }
        self.st.resting_leg1.push(rest);
        Ok(None)
    }

    fn reject_admission(
        &mut self,
        frame: &BasisReplayFrame,
        order: &SameKernelPendingOrder,
        reason: AdmissionRejection,
    ) -> Result<SequentialAction> {
        let stats = self.passive_stats();
        match reason {
            AdmissionRejection::StaleBook => stats.rejected_stale_book += 1,
            AdmissionRejection::Crossing => stats.rejected_crossing += 1,
        }
        // The simulator allocated a handle on submission. Removing it does not send a
        // venue cancel or spend cancel capacity on an order that never rested.
        self.gw_cancel(order)?;
        self.leg1_terminal(frame, order, Decimal::ZERO, 0.0)
    }

    fn try_admit(&mut self, frame: &BasisReplayFrame, rest: &mut RestingLeg1) -> Admission {
        let raw = &frame.primary;
        let now_ms = frame.now_ms;
        let max_age = self.cfg.core.max_primary_book_age_ms;
        if now_ms > rest.arrived_ms.saturating_add(max_age) {
            return Admission::Rejected(AdmissionRejection::StaleBook);
        }
        let fresh = book_fresh(raw, now_ms, max_age);
        if fresh && raw.source_ms <= rest.arrived_ms && raw.source_ms >= rest.pre_arrival_source_ms
        {
            rest.pre_arrival_cross = would_cross(raw, rest.order.is_buy, rest.order.limit_price);
            rest.pre_arrival_source_ms = raw.source_ms;
            rest.pre_arrival_queue_depth =
                same_side_queue_depth(raw, rest.order.is_buy, rest.order.limit_price);
        }
        if raw.source_ms < rest.arrived_ms {
            return Admission::Waiting;
        }
        if !fresh || rest.pre_arrival_source_ms == 0 {
            return Admission::Rejected(AdmissionRejection::StaleBook);
        }
        if now_ms > rest.arrived_ms {
            let stats = self.passive_stats();
            stats.admission_resolved_late += 1;
            match (rest.arrival_frame_cross, rest.pre_arrival_cross) {
                (false, true) => stats.admission_flipped_to_reject += 1,
                (true, false) => stats.admission_flipped_to_rest += 1,
                _ => {}
            }
        }
        if rest.pre_arrival_cross {
            return Admission::Rejected(AdmissionRejection::Crossing);
        }
        let queue_frac = self
            .cfg
            .track02_extensions
            .map_or(0.0, |e| e.leg1_passive_queue_ahead_fraction);
        if queue_frac > 0.0
            && let Some(frac_dec) = Decimal::from_f64_retain(queue_frac)
        {
            rest.queue_ahead_remaining = rest.pre_arrival_queue_depth * frac_dec;
        }
        rest.admitted = true;
        Admission::Admitted
    }

    /// Advance every resting passive Leg 1 against this frame's book; returns follow-up actions.
    pub(super) fn process_resting_leg1(
        &mut self,
        frame: &BasisReplayFrame,
    ) -> Result<Vec<SequentialAction>> {
        if self.st.resting_leg1.is_empty() {
            return Ok(Vec::new());
        }
        let drained = std::mem::take(&mut self.st.resting_leg1);
        let mut followups = Vec::new();
        let max_age = self.cfg.core.max_primary_book_age_ms;
        let notif_delay_ms = self
            .cfg
            .track02_extensions
            .map_or(0, |e| e.leg1_passive_fill_notification_delay_ms);
        for mut rest in drained {
            if !rest.admitted {
                match self.try_admit(frame, &mut rest) {
                    Admission::Waiting => {
                        self.request_due_cancel(frame, &mut rest);
                        self.st.resting_leg1.push(rest);
                        continue;
                    }
                    Admission::Rejected(reason) => {
                        followups.push(self.reject_admission(frame, &rest.order, reason)?);
                        continue;
                    }
                    // Keep going: this frame may already carry a strict cross after `T_arr`.
                    Admission::Admitted => {
                        if let Some(cancel) = rest.cancel {
                            self.passive_stats().cancels_requested_before_admission += 1;
                            self.record_passive_cancel(cancel, frame.now_ms);
                        }
                    }
                }
            }
            self.step_resting(frame, &mut rest)?;
            if !rest.terminal_latched && rest.is_terminal(frame.now_ms, max_age) {
                rest.terminal_latched = true;
                if rest.filled > Decimal::ZERO && notif_delay_ms > 0 {
                    let fill_ready_ms = rest
                        .last_fill_local_ms
                        .unwrap_or(frame.now_ms)
                        .saturating_add(notif_delay_ms);
                    rest.terminal_notify_at_ms = Some(frame.now_ms.max(fill_ready_ms));
                }
            }
            let notify_ready = rest
                .terminal_notify_at_ms
                .is_none_or(|ready_ms| frame.now_ms >= ready_ms);
            if rest.terminal_latched && notify_ready {
                followups.push(self.finish_resting(frame, rest)?);
            } else {
                self.st.resting_leg1.push(rest);
            }
        }
        Ok(followups)
    }

    fn step_resting(&mut self, frame: &BasisReplayFrame, rest: &mut RestingLeg1) -> Result<()> {
        if rest.terminal_latched {
            return Ok(());
        }
        let now_ms = frame.now_ms;
        self.request_due_cancel(frame, rest);
        let raw = &frame.primary;
        let max_age = self.cfg.core.max_primary_book_age_ms;
        // Even an aged frame can prove the exchange clock has passed the cancel boundary.
        rest.observe_cancel(raw, now_ms);
        let snapshot = (raw.receipt_ms, raw.source_ms);
        if rest.cancel_observed
            || rest
                .last_depth_consumed_snapshot
                .is_some_and(|(receipt, source)| {
                    raw.source_ms < source || (raw.source_ms == source && raw.receipt_ms <= receipt)
                })
            || raw.source_ms <= rest.arrived_ms
            || !book_fresh(raw, now_ms, max_age)
        {
            return Ok(());
        }
        let ord = &rest.order;
        // Depth already consumed by earlier fills on an unchanged band cannot fill again.
        let eff = self
            .depletion
            .as_mut()
            .map(|d| d.materialized_book(PairedLeg::Primary, raw, false));
        let remaining = ord.qty - rest.filled;
        let raw_cross =
            strict_cross_depth(eff.as_ref().unwrap_or(raw), ord.is_buy, ord.limit_price);
        let consumed_ahead = raw_cross.min(rest.queue_ahead_remaining);
        rest.queue_ahead_remaining -= consumed_ahead;
        if consumed_ahead > Decimal::ZERO
            && self.cfg.execution_latency.book_depletion_mode
                == BookDepletionMode::CausalDeltaPessimistic
            && let Some(dep) = self.depletion.as_mut()
        {
            dep.record_fill(PairedLeg::Primary, raw, ord.is_buy, consumed_ahead);
        }
        if raw_cross == Decimal::ZERO {
            rest.had_prior_queue_depletion = false;
        } else if consumed_ahead > Decimal::ZERO {
            let stats = self.passive_stats();
            stats.total_queue_depletion_events += 1;
            if rest.had_prior_queue_depletion {
                stats.cross_frame_queue_depletion_events += 1;
            }
            rest.had_prior_queue_depletion = true;
        }
        let depth = (raw_cross - consumed_ahead).min(remaining);
        let q = quantize_step_qty(depth, self.cfg.constraints.primary_step_size)
            .unwrap_or(Decimal::ZERO);
        if consumed_ahead > Decimal::ZERO || q > Decimal::ZERO {
            rest.last_depth_consumed_snapshot = Some(snapshot);
        }
        if q > Decimal::ZERO {
            self.fill_resting(frame, rest, q)?;
            rest.last_fill_local_ms = Some(now_ms);
            let ext = self.cfg.track02_extensions;
            if ext.is_some_and(|e| e.leg1_passive_cancel_on_partial_fill)
                && rest.filled < rest.order.qty
                && rest.cancel.is_none()
                && rest.pending_partial_cancel_at_ms.is_none()
            {
                let notif_delay = ext.map_or(0, |e| e.leg1_passive_fill_notification_delay_ms);
                let trigger_ms = now_ms.saturating_add(notif_delay);
                rest.pending_partial_cancel_at_ms = Some(trigger_ms);
                if notif_delay == 0 {
                    self.request_due_cancel(frame, rest);
                }
            }
        }
        Ok(())
    }

    fn request_due_cancel(&mut self, frame: &BasisReplayFrame, rest: &mut RestingLeg1) {
        let now_ms = frame.now_ms;
        if rest.cancel.is_some() || rest.filled >= rest.order.qty {
            return;
        }
        let drain_ms = self
            .cfg
            .window
            .eval_end_ms
            .saturating_add(1)
            .max(rest.arrived_ms);
        let (at, cause) = if drain_ms < rest.rest_until_ms {
            (drain_ms, CancelCause::Drain)
        } else {
            (rest.rest_until_ms, CancelCause::Expired)
        };
        let Some(cause) = (if at <= now_ms {
            Some(cause)
        } else if rest
            .pending_partial_cancel_at_ms
            .is_some_and(|trigger_ms| now_ms >= trigger_ms)
        {
            Some(CancelCause::PartialFill)
        } else {
            self.edge_cancel_cause(frame, rest)
        }) else {
            return;
        };
        let cancel = PassiveCancel {
            requested_ms: now_ms,
            effective_ms: now_ms.saturating_add(self.cfg.execution_latency.cancel_delay_ms),
            cause,
        };
        rest.cancel = Some(cancel);
        if rest.admitted {
            self.record_passive_cancel(cancel, now_ms);
        }
    }

    fn record_passive_cancel(&mut self, cancel: PassiveCancel, observed_ms: u64) {
        match cancel.cause {
            CancelCause::Expired => {}
            CancelCause::Drain => self.passive_stats().drain_cancels += 1,
            CancelCause::ImminentFunding => {
                self.passive_stats().drain_cancels += 1;
                self.st.imminent_funding_passive_preempts += 1;
            }
            CancelCause::EdgeFloor => self.passive_stats().edge_floor_cancels += 1,
            CancelCause::HedgeUnavailable => self.passive_stats().unavailable_hedge_cancels += 1,
            CancelCause::PartialFill => self.passive_stats().partial_fill_cancels += 1,
        }
        if let Some(b) = self.budget_for_leg(SequentialLeg::Entropy) {
            b.borrow_mut()
                .record_observed_cancel(cancel.requested_ms, observed_ms);
        }
        let prev = self.last_cancel_or_order_ms.unwrap_or(0);
        self.last_cancel_or_order_ms = Some(prev.max(cancel.requested_ms));
    }

    fn edge_cancel_cause(
        &self,
        frame: &BasisReplayFrame,
        rest: &RestingLeg1,
    ) -> Option<CancelCause> {
        let (now_ms, order) = (frame.now_ms, &rest.order);
        let SameKernelOrderKind::Leg1 { is_entry } = order.kind else {
            return None;
        };
        if !is_entry
            && (now_ms > self.cfg.window.eval_end_ms || self.engine.is_position_timed_out(now_ms))
        {
            return Some(CancelCause::Drain);
        }
        if !is_entry
            && !self.st.current_fx_voluntary_exit_blocked
            && self.imminent_funding_preempts_resting_exit(frame, rest.order.qty - rest.filled)
        {
            return Some(CancelCause::ImminentFunding);
        }
        let (threshold_bp, fee_bps) = self
            .engine
            .config()
            .passive_leg1_cancel_threshold_and_fees(is_entry)?;
        let Some(hedge) = self
            .last_visible_hedge
            .as_ref()
            .filter(|hedge| book_fresh(hedge, now_ms, self.cfg.core.max_hedge_book_age_ms))
        else {
            return Some(CancelCause::HedgeUnavailable);
        };
        if self.fx_enabled() {
            let fx_blocked = if is_entry {
                self.st.current_fx_entry_blocked
            } else {
                self.st.current_fx_voluntary_exit_blocked
            };
            if fx_blocked {
                return Some(CancelCause::HedgeUnavailable);
            }
        }
        let eval_limit = if self.fx_enabled() {
            let s = self
                .st
                .current_eval_fx_scales
                .unwrap_or(crate::strategy::pair_basis::FxScaleTriple::PARITY)
                .for_primary_side(order.is_buy);
            match order.limit_price.checked_mul(s) {
                Some(px) => px,
                None => return Some(CancelCause::HedgeUnavailable),
            }
        } else {
            order.limit_price
        };
        match passive_leg1_net_edge_bps(order.is_buy, eval_limit, hedge, fee_bps) {
            Some(edge) => (edge < threshold_bp).then_some(CancelCause::EdgeFloor),
            None => Some(CancelCause::HedgeUnavailable),
        }
    }

    fn fill_resting(
        &mut self,
        frame: &BasisReplayFrame,
        rest: &mut RestingLeg1,
        q: Decimal,
    ) -> Result<()> {
        let taker_bps = self.cfg.primary_taker_fee_bps;
        let maker_bps = self.cfg.primary_maker_fee_bps.unwrap_or(taker_bps);
        let ord = &rest.order;
        let raw = &frame.primary;
        let prev_fees = self.ledger.fees_usd;
        let settle_scale = self.primary_fill_settle_scale(frame, ord.is_buy);
        let exec_px = ord
            .limit_price
            .checked_mul(settle_scale)
            .context("passive primary settlement FX overflow")?;
        fill_leg_at_touch(
            &mut self.inv_primary,
            &mut self.primary_cost,
            &mut self.ledger,
            LegTouchFill {
                leg: PairedLeg::Primary,
                is_buy: ord.is_buy,
                qty: q,
                exec_px,
                fee_bps: maker_bps,
                count_traded_notional: true,
            },
        )?;
        let fee_usd = self.ledger.fees_usd - prev_fees;
        rest.fees_usd += fee_usd;
        self.funding_tracker.observe_passive_fill(
            raw.source_ms,
            frame.now_ms,
            if ord.is_buy { q } else { -q },
        );
        self.entropy_gw
            .simulate_fill(&ord.client_id, q, ord.limit_price)?;
        if let Some(dep) = self.depletion.as_mut() {
            dep.record_fill(PairedLeg::Primary, raw, ord.is_buy, q);
        }
        let is_entry = matches!(ord.kind, SameKernelOrderKind::Leg1 { is_entry: true });
        if rest.filled.is_zero() && is_entry {
            self.funding_tracker
                .observe_entry_carry(frame.funding_clock, ord.is_buy);
        }
        rest.filled += q;
        let notional = (q * exec_px).to_f64().unwrap_or(0.0);
        let mid = ((raw.bid_px + raw.ask_px) * Decimal::new(5, 1) * settle_scale - exec_px) * q;
        let markout = mid.to_f64().unwrap_or(0.0) * if ord.is_buy { 1.0 } else { -1.0 };
        let in_cancel_window = rest.cancel.is_some_and(|c| raw.source_ms >= c.requested_ms);
        let cancel_window = rest.cancel.filter(|_| in_cancel_window).map(|c| {
            super::same_kernel_episodes::CancelWindowFill {
                cancel_requested_ms: c.requested_ms,
                cancel_effective_ms: c.effective_ms,
                venue_ms: raw.source_ms,
                observed_ms: frame.now_ms,
            }
        });
        if (self.episodes.is_some() || self.cycles.is_some()) && is_entry {
            use super::same_kernel_episodes::{EntryLiquidity, OpeningFill};
            self.record_episode_fill(OpeningFill {
                qty: q,
                price: exec_px,
                fee_usd,
                venue_ms: raw.source_ms,
                observed_ms: frame.now_ms,
                liquidity: EntryLiquidity::Maker,
                primary: true,
                cancel_window,
            });
        } else if let Some(cancel) = cancel_window {
            self.record_cancel_window_fill(cancel);
        }
        if in_cancel_window {
            self.st.cancel_in_flight_toxic_fills += 1;
        }
        let late = rest.cancel.is_some_and(|c| frame.now_ms >= c.effective_ms);
        let stats = self.passive_stats();
        stats.fills_observed_after_cancel_effective += u64::from(late);
        stats.maker_filled_notional_usd += notional;
        stats.fee_saving_usd += notional * (taker_bps - maker_bps) / 10_000.0;
        stats.fill_markout_usd += markout;
        if in_cancel_window {
            stats.filled_in_cancel_window += 1;
            stats.toxic_fill_markout_usd += markout;
        } else {
            stats.filled_resting += 1;
        }
        Ok(())
    }

    fn finish_resting(
        &mut self,
        frame: &BasisReplayFrame,
        rest: RestingLeg1,
    ) -> Result<SequentialAction> {
        if let Some(cancel) = rest.cancel {
            let wait = frame.now_ms.saturating_sub(cancel.effective_ms);
            let stats = self.passive_stats();
            stats.terminal_wait_after_cancel_ms_total += wait;
            stats.terminal_wait_after_cancel_ms_max =
                stats.terminal_wait_after_cancel_ms_max.max(wait);
        }
        let unfilled = rest.order.qty - rest.filled;
        if unfilled > Decimal::ZERO {
            let missed = (unfilled * rest.order.limit_price * self.primary_mtm_scale())
                .to_f64()
                .unwrap_or(0.0);
            let stats = self.passive_stats();
            stats.missed_fill_notional_usd += missed;
            if rest.filled.is_zero() {
                stats.expired_unfilled += 1;
            }
            self.gw_cancel(&rest.order)?;
        }
        if rest.filled > Decimal::ZERO
            && matches!(
                rest.order.kind,
                SameKernelOrderKind::Leg1 { is_entry: false }
            )
        {
            self.passive_stats().exits_passive_maker += 1;
        }
        self.leg1_terminal(frame, &rest.order, rest.filled, rest.fees_usd)
    }

    fn gw_cancel(&mut self, order: &SameKernelPendingOrder) -> Result<()> {
        let _ = self.entropy_gw.cancel_order(
            self.entropy_market_id,
            &order.client_id,
            Some(&order.gw_order_id),
        )?;
        Ok(())
    }

    fn leg1_terminal(
        &mut self,
        frame: &BasisReplayFrame,
        order: &SameKernelPendingOrder,
        filled: Decimal,
        fee_usd: f64,
    ) -> Result<SequentialAction> {
        self.clock.advance_ns(100_000);
        let mono_ns = self.clock.now_monotonic_ns().0;
        let vis_primary = self.eval_last_visible_primary_for_terminal(frame);
        let vis_hedge = self.last_visible_hedge.as_ref().unwrap_or(&frame.hedge);
        let avg_fill_px = if filled > Decimal::ZERO {
            order
                .limit_price
                .checked_mul(self.primary_fill_settle_scale(frame, order.is_buy))
                .context("passive leg1 terminal FX overflow")?
        } else {
            Decimal::ZERO
        };
        self.engine.on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: frame.now_ms,
            mono_ns,
            client_id: &order.client_id,
            venue_order_id: Some(&order.gw_order_id),
            filled_qty: filled,
            avg_fill_px,
            fee_usd,
            status_label: if filled > Decimal::ZERO {
                "filled"
            } else {
                "canceled"
            },
            entropy_book: &vis_primary,
            lighter_book: vis_hedge,
            daily_loss: &self.daily_loss,
        })
    }

    /// Entry notional still reserved by resting passive Leg 1 orders and their pending hedges
    /// at hedge mid `hm`, split by `(primary_usd, hedge_usd)`.
    pub(super) fn resting_leg1_reserved_notional_by_leg_at(&self, hm: f64) -> (f64, f64) {
        self.st
            .resting_leg1
            .iter()
            .filter(|r| matches!(r.order.kind, SameKernelOrderKind::Leg1 { is_entry: true }))
            .fold((0.0_f64, 0.0_f64), |(p_acc, h_acc), r| {
                let q = (r.order.qty - r.filled).to_f64().unwrap_or(0.0);
                let px = (r.order.limit_price * self.primary_mtm_scale())
                    .to_f64()
                    .unwrap_or(0.0);
                let hedge_px = match self.engine.state() {
                    SequentialState::Leg1InFlight(pending) => {
                        pending.decision_leg2_px.to_f64().unwrap_or(hm)
                    }
                    _ => hm,
                };
                (
                    p_acc + q * px,
                    h_acc + r.order.qty.to_f64().unwrap_or(0.0) * hedge_px,
                )
            })
    }
}

impl RestingLeg1 {
    fn observe_cancel(&mut self, book: &NormalizedLegBook, now_ms: u64) {
        let causal = book.source_ms <= now_ms && book.receipt_ms <= now_ms;
        if causal && self.cancel.is_some_and(|c| book.source_ms > c.effective_ms) {
            self.cancel_observed = true;
        }
    }

    /// Terminal once fully filled, or once the cancel is effective on the exchange clock, or once
    /// the local clock passes `E` by the primary book age limit without such evidence.
    fn is_terminal(&self, now_ms: u64, max_age_ms: u64) -> bool {
        self.filled == self.order.qty
            || self.cancel.is_some_and(|cancel| {
                self.cancel_observed || now_ms >= cancel.effective_ms.saturating_add(max_age_ms)
            })
    }
}

fn book_fresh(book: &NormalizedLegBook, now_ms: u64, max_age_ms: u64) -> bool {
    [book.receipt_ms, book.source_ms]
        .into_iter()
        .all(|t| t > 0 && t <= now_ms && now_ms - t <= max_age_ms)
}

#[cfg(test)]
#[path = "basis_replay_passive_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "basis_replay_passive_e1_tests.rs"]
mod e1_tests;
