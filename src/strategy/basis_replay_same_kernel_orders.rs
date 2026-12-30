use super::*;
use crate::strategy::sequential_basis::{SequentialAction, SequentialLeg};

impl same_kernel::SameKernelSession<'_> {
    fn effective_delay_ms(&mut self, leg: SequentialLeg) -> u64 {
        let base = match leg {
            SequentialLeg::Entropy => self.cfg.execution_latency.primary_order_delay_ms,
            SequentialLeg::Lighter => self.cfg.execution_latency.hedge_order_delay_ms,
        };
        let span = self.cfg.execution_latency.order_delay_jitter_ms;
        if span == 0 {
            return base;
        }
        self.jitter_state.as_mut().map_or(base, |st| {
            base.saturating_add(splitmix64_next(st) % span.saturating_add(1))
        })
    }

    pub(super) fn submit_and_dispatch(
        &mut self,
        mut req: SameKernelSubmitReq,
        frame: &BasisReplayFrame,
    ) -> Result<Option<SequentialAction>> {
        if !self.unscale_submit_req_if_primary(&mut req, frame) {
            self.st.needs_reconcile = true;
            return Ok(None);
        }
        self.start_episode(frame.now_ms, &req);
        let delay = self.effective_delay_ms(req.leg);
        let (gw, market_id) = match req.leg {
            SequentialLeg::Entropy => (&mut self.entropy_gw, self.entropy_market_id),
            SequentialLeg::Lighter => (&mut self.lighter_gw, self.lighter_market_id),
        };
        let gw_order_id = gw
            .submit_quote(&OrderSubmitRequest {
                client_id: req.client_id.clone(),
                market_id,
                side: if req.is_buy {
                    OmsSide::Buy
                } else {
                    OmsSide::Sell
                },
                // SimVenueGateway only holds resting handles for Alo/Gtt; finish_gw_order checks `order.time_in_force`.
                time_in_force: if req.time_in_force.is_post_only() {
                    OmsTimeInForce::Alo
                } else {
                    OmsTimeInForce::Gtt
                },
                reduce_only: req.reduce_only,
                price: req.limit_price,
                qty: req.qty,
            })?
            .order_id;
        self.record_dispatch_budget(req.leg, frame.now_ms);
        self.last_cancel_or_order_ms = Some(frame.now_ms);
        let order = SameKernelPendingOrder {
            kind: req.kind,
            leg: req.leg,
            client_id: req.client_id,
            gw_order_id,
            is_buy: req.is_buy,
            qty: req.qty,
            limit_price: req.limit_price,
            time_in_force: req.time_in_force,
            reduce_only: req.reduce_only,
            exec_at_ms: if delay == 0 {
                0
            } else {
                frame.now_ms.saturating_add(delay)
            },
        };
        if order.exec_at_ms > frame.now_ms {
            self.pending_orders.push(order);
            return Ok(None);
        }
        self.finish_gw_order(frame, order)
    }
}

pub(super) fn effective_core_with_roundtrip_fee_gate(cfg: &BasisReplayConfig) -> BasisCoreConfig {
    let mut core = cfg.core.clone();
    let gate_active = cfg.execution_latency.enforce_roundtrip_fee_gate
        || cfg.execution_latency.roundtrip_fee_bps.is_some();
    if gate_active {
        let mandatory_4leg_bps = cfg
            .execution_latency
            .roundtrip_fee_bps
            .unwrap_or(2.0 * (cfg.primary_taker_fee_bps + cfg.hedge_taker_fee_bps));
        let existing_4leg_bps = core.total_roundtrip_fee_bps();
        if existing_4leg_bps < mandatory_4leg_bps {
            if cfg.execution_latency.roundtrip_fee_bps.is_none()
                && existing_4leg_bps.abs() <= f64::EPSILON
            {
                core.primary_entry_fee_bps = cfg.primary_taker_fee_bps;
                core.primary_exit_fee_bps = cfg.primary_taker_fee_bps;
                core.hedge_entry_fee_bps = cfg.hedge_taker_fee_bps;
                core.hedge_exit_fee_bps = cfg.hedge_taker_fee_bps;
            } else {
                core.primary_entry_fee_bps += mandatory_4leg_bps - existing_4leg_bps;
            }
        }
    }
    core
}
