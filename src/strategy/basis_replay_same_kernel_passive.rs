//! Track 02 time-limited primary-leg ALO for the same-kernel replay.
//!
//! An entry Leg 1 tagged `Alo` is rejected at arrival when it would cross. Otherwise it rests
//! and fills only on a strict trade-through (`ask < limit` for a buy, `bid > limit` for a sell),
//! at its own limit with the maker fee. The wait budget, an optional edge floor, and the drain
//! phase trigger a cancel. Strict crosses inside the cancel window still fill and are counted as
//! cancel-in-flight toxic fills. Hedge the cumulative fill once the primary order is terminal,
//! including fills received while cancellation is in flight.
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
    pub drain_cancels: u64,
    pub maker_filled_notional_usd: f64,
    /// `maker_filled_notional_usd * (taker - maker)` for the Leg 1 venue.
    pub fee_saving_usd: f64,
    /// Limit-price notional of orders or remainders cancelled without a fill.
    pub missed_fill_notional_usd: f64,
    /// Signed `(mid - limit) * qty` for buys (mirrored for sells) at each passive fill.
    pub fill_markout_usd: f64,
    /// The `fill_markout_usd` share earned by fills inside the cancel window.
    pub toxic_fill_markout_usd: f64,
}

pub(super) struct RestingLeg1 {
    order: SameKernelPendingOrder,
    arrived_ms: u64,
    rest_until_ms: u64,
    cancel_effective_ms: Option<u64>,
    filled: Decimal,
    fees_usd: f64,
    last_fill_snapshot: Option<(u64, u64)>,
}

#[derive(Clone, Copy, PartialEq)]
enum CancelCause {
    Expired,
    EdgeFloor,
    Drain,
}

impl SameKernelPendingOrder {
    pub(super) fn is_passive_leg1(&self) -> bool {
        self.time_in_force.is_post_only()
            && matches!(self.kind, SameKernelOrderKind::Leg1 { is_entry: true })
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
        if !book_fresh(raw, now_ms, self.cfg.core.max_primary_book_age_ms) {
            self.passive_stats().rejected_stale_book += 1;
            self.gw_cancel(&order)?;
            return self
                .leg1_terminal(frame, &order, Decimal::ZERO, 0.0)
                .map(Some);
        }
        if would_cross(raw, order.is_buy, order.limit_price) {
            self.passive_stats().rejected_crossing += 1;
            self.gw_cancel(&order)?;
            return self
                .leg1_terminal(frame, &order, Decimal::ZERO, 0.0)
                .map(Some);
        }
        let wait_ms = self
            .cfg
            .track02_extensions
            .map_or(0, |e| e.leg1_passive_wait_ms);
        let mut rest = RestingLeg1 {
            order,
            arrived_ms: now_ms,
            rest_until_ms: now_ms.saturating_add(wait_ms),
            cancel_effective_ms: None,
            filled: Decimal::ZERO,
            fees_usd: 0.0,
            last_fill_snapshot: None,
        };
        self.request_due_cancel(now_ms, &mut rest);
        if rest.is_terminal(now_ms) {
            return self.finish_resting(frame, rest).map(Some);
        }
        self.st.resting_leg1.push(rest);
        Ok(None)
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
        for mut rest in drained {
            self.step_resting(frame, &mut rest)?;
            if rest.is_terminal(frame.now_ms) {
                followups.push(self.finish_resting(frame, rest)?);
            } else {
                self.st.resting_leg1.push(rest);
            }
        }
        Ok(followups)
    }

    fn step_resting(&mut self, frame: &BasisReplayFrame, rest: &mut RestingLeg1) -> Result<()> {
        let now_ms = frame.now_ms;
        self.request_due_cancel(now_ms, rest);
        let raw = &frame.primary;
        let snapshot = (raw.receipt_ms, raw.source_ms);
        if rest.is_terminal(now_ms)
            || rest.last_fill_snapshot == Some(snapshot)
            || raw.source_ms <= rest.arrived_ms
            || !book_fresh(raw, now_ms, self.cfg.core.max_primary_book_age_ms)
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
        let depth = strict_cross_depth(eff.as_ref().unwrap_or(raw), ord.is_buy, ord.limit_price)
            .min(remaining);
        let q = quantize_step_qty(depth, self.cfg.constraints.primary_step_size)
            .unwrap_or(Decimal::ZERO);
        if q > Decimal::ZERO {
            self.fill_resting(frame, rest, q)?;
            rest.last_fill_snapshot = Some(snapshot);
        }
        Ok(())
    }

    fn request_due_cancel(&mut self, now_ms: u64, rest: &mut RestingLeg1) {
        if rest.cancel_effective_ms.is_some() {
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
        let (request_ms, cause) = if at <= now_ms {
            (at, cause)
        } else if self.edge_decayed(now_ms, &rest.order) {
            (now_ms, CancelCause::EdgeFloor)
        } else {
            return;
        };
        match cause {
            CancelCause::Expired => {}
            CancelCause::Drain => self.passive_stats().drain_cancels += 1,
            CancelCause::EdgeFloor => self.passive_stats().edge_floor_cancels += 1,
        }
        rest.cancel_effective_ms =
            Some(request_ms.saturating_add(self.cfg.execution_latency.cancel_delay_ms));
        record_replay_leg_cancel(self.budget_for_leg(rest.order.leg), request_ms);
        self.last_cancel_or_order_ms = Some(request_ms);
    }

    fn edge_decayed(&self, now_ms: u64, order: &SameKernelPendingOrder) -> bool {
        let Some(floor) = self
            .cfg
            .track02_extensions
            .and_then(|e| e.leg1_passive_cancel_edge_floor_bps)
        else {
            return false;
        };
        self.last_visible_hedge.as_ref().is_some_and(|hedge| {
            book_fresh(hedge, now_ms, self.cfg.core.max_hedge_book_age_ms)
                && passive_leg1_net_edge_bps(
                    order.is_buy,
                    order.limit_price,
                    hedge,
                    self.engine.config().passive_leg1_roundtrip_fee_bps(),
                )
                .is_some_and(|edge| edge < floor)
        })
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
        fill_leg_at_touch(
            &mut self.inv_primary,
            &mut self.primary_cost,
            &mut self.ledger,
            LegTouchFill {
                is_buy: ord.is_buy,
                qty: q,
                exec_px: ord.limit_price,
                fee_bps: maker_bps,
                count_traded_notional: true,
            },
        )?;
        rest.fees_usd += self.ledger.fees_usd - prev_fees;
        self.entropy_gw
            .simulate_fill(&ord.client_id, q, ord.limit_price)?;
        if let Some(dep) = self.depletion.as_mut() {
            dep.record_fill(PairedLeg::Primary, raw, ord.is_buy, q);
        }
        if rest.filled.is_zero() {
            self.funding_tracker
                .observe_entry_carry(frame.funding_clock, ord.is_buy);
        }
        rest.filled += q;
        let notional = (q * ord.limit_price).to_f64().unwrap_or(0.0);
        let mid = ((raw.bid_px + raw.ask_px) * Decimal::new(5, 1) - ord.limit_price) * q;
        let markout = mid.to_f64().unwrap_or(0.0) * if ord.is_buy { 1.0 } else { -1.0 };
        let in_cancel_window = rest.cancel_effective_ms.is_some();
        if in_cancel_window {
            self.st.cancel_in_flight_toxic_fills += 1;
        }
        let stats = self.passive_stats();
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
        let unfilled = rest.order.qty - rest.filled;
        if unfilled > Decimal::ZERO {
            let missed = (unfilled * rest.order.limit_price).to_f64().unwrap_or(0.0);
            let stats = self.passive_stats();
            stats.missed_fill_notional_usd += missed;
            if rest.filled.is_zero() {
                stats.expired_unfilled += 1;
            }
            self.gw_cancel(&rest.order)?;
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
        let vis_primary = self.last_visible_primary.as_ref().unwrap_or(&frame.primary);
        let vis_hedge = self.last_visible_hedge.as_ref().unwrap_or(&frame.hedge);
        self.engine.on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: frame.now_ms,
            mono_ns,
            client_id: &order.client_id,
            venue_order_id: Some(&order.gw_order_id),
            filled_qty: filled,
            avg_fill_px: if filled > Decimal::ZERO {
                order.limit_price
            } else {
                Decimal::ZERO
            },
            fee_usd,
            status_label: if filled > Decimal::ZERO {
                "filled"
            } else {
                "canceled"
            },
            entropy_book: vis_primary,
            lighter_book: vis_hedge,
            daily_loss: &self.daily_loss,
        })
    }

    /// Entry notional still reserved by resting passive Leg 1 orders and their pending hedges.
    pub(super) fn resting_leg1_reserved_notional_usd(&self) -> f64 {
        self.st
            .resting_leg1
            .iter()
            .map(|r| {
                let q = (r.order.qty - r.filled).to_f64().unwrap_or(0.0);
                let px = r.order.limit_price.to_f64().unwrap_or(0.0);
                let hedge_px = match self.engine.state() {
                    SequentialState::Leg1InFlight(pending) => {
                        pending.decision_leg2_px.to_f64().unwrap_or(self.last_hm)
                    }
                    _ => self.last_hm,
                };
                q * px + r.order.qty.to_f64().unwrap_or(0.0) * hedge_px
            })
            .sum()
    }
}

impl RestingLeg1 {
    fn is_terminal(&self, now_ms: u64) -> bool {
        self.filled == self.order.qty
            || self
                .cancel_effective_ms
                .is_some_and(|effective| now_ms >= effective)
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
