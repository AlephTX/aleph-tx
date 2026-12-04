//! Fill attribution for bounded hedge retries and orphan reductions.
use super::*;

#[derive(Clone, Debug, Default, PartialEq)]
struct FillTotal {
    qty: Decimal,
    notional: Decimal,
    missing_price: bool,
}

impl FillTotal {
    fn add(&mut self, qty: Decimal, px: Decimal) {
        if qty > Decimal::ZERO {
            self.qty += qty;
            self.notional += qty * px;
            self.missing_price |= px <= Decimal::ZERO;
        }
    }

    fn vwap(&self) -> Decimal {
        if self.missing_price || self.qty.is_zero() {
            Decimal::ZERO
        } else {
            self.notional / self.qty
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct OrphanAttribution {
    first_leg: SequentialLeg,
    first_buy: bool,
    first_qty: Decimal,
    hedge: FillTotal,
    unwind: FillTotal,
}

impl OrphanAttribution {
    pub(super) fn new(
        first_leg: SequentialLeg,
        first_buy: bool,
        first_qty: Decimal,
        hedge_qty: Decimal,
        hedge_px: Decimal,
    ) -> Self {
        let mut hedge = FillTotal::default();
        hedge.add(hedge_qty, hedge_px);
        Self {
            first_leg,
            first_buy,
            first_qty,
            hedge,
            unwind: FillTotal::default(),
        }
    }

    fn record(&mut self, leg: SequentialLeg, qty: Decimal, px: Decimal) {
        if leg == self.first_leg {
            self.unwind.add(qty, px);
        } else {
            self.hedge.add(qty, px);
        }
    }
}

impl SequentialBasisEngine {
    /// Confirm an orphan protective unwind / bounded hedge fill or terminal.
    pub fn on_orphan_unwind_terminal(
        &mut self,
        inp: SequentialLegTerminalInput<'_>,
    ) -> Result<SequentialAction> {
        let mut pending = match &self.state {
            SequentialState::OrphanUnwindActive(p) => p.clone(),
            other => bail!("on_orphan_unwind_terminal called in unexpected state {other:?}"),
        };
        ensure!(
            pending.active_unwind_client_id.as_deref() == Some(inp.client_id),
            "Orphan unwind client_id mismatch: got {}, expected {:?}",
            inp.client_id,
            pending.active_unwind_client_id
        );
        let leg = pending
            .active_unwind_leg
            .context("missing active_unwind_leg")?;
        let is_flatten_first_leg = leg == pending.orphan_leg;
        let unwind_is_buy = !pending.orphan_is_buy;

        let _mono = self.next_mono(inp.mono_ns);
        let px = if inp.avg_fill_px > Decimal::ZERO {
            inp.avg_fill_px
        } else {
            pending.leg1_avg_px
        };
        let _ = inp.status_label;
        self.settle_oms_order_terminal(OmsTerminalSettleInput {
            leg,
            client_id: inp.client_id,
            trade_id: format!("uw-{}-{}", pending.intent_id, inp.client_id),
            venue_order_id: inp.venue_order_id,
            is_buy: unwind_is_buy,
            filled_qty: inp.filled_qty,
            fill_px: px,
            fee_usd: inp.fee_usd,
            mono_ns: self.last_monotonic_ns,
        });
        if inp.filled_qty > Decimal::ZERO {
            let sign = if unwind_is_buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            match leg {
                SequentialLeg::Entropy => self.inv_entropy += sign * inp.filled_qty,
                SequentialLeg::Lighter => self.inv_lighter += sign * inp.filled_qty,
            }
        }

        pending
            .attribution
            .record(leg, inp.filled_qty, inp.avg_fill_px);
        pending.orphan_qty = (pending.orphan_qty - inp.filled_qty).max(Decimal::ZERO);
        pending.leg1_fee_usd += inp.fee_usd.max(0.0);
        pending.active_unwind_client_id = None;
        pending.active_unwind_leg = None;

        let step_tol = self
            .constraints
            .entropy_step_size()
            .min(self.constraints.lighter_step_size())
            * Decimal::new(5, 1);

        if pending.orphan_qty <= step_tol {
            let outcome = if is_flatten_first_leg {
                ShortfallOutcome::OrphanUnwound
            } else {
                ShortfallOutcome::RecoveredWithinBound
            };
            self.push_shortfall_and_idle(
                ShortfallComputeInput {
                    intent_id: pending.intent_id,
                    ts_ms: inp.now_ms,
                    first_leg: pending.attribution.first_leg,
                    direction_entropy_buy: pending.direction_entropy_buy,
                    first_leg_is_buy: pending.attribution.first_buy,
                    target_qty: pending.attribution.first_qty,
                    filled_leg1_qty: pending.attribution.first_qty,
                    filled_leg2_qty: pending.attribution.hedge.qty,
                    unwind_qty: pending.attribution.unwind.qty,
                    decision_leg1_px: pending.decision_leg1_px,
                    arrival_leg1_px: if pending.leg1_avg_px > Decimal::ZERO {
                        pending.leg1_avg_px
                    } else {
                        pending.decision_leg1_px
                    },
                    fill_leg1_px: pending.leg1_avg_px,
                    decision_leg2_px: pending.decision_leg2_px,
                    fill_leg2_px: pending.attribution.hedge.vwap(),
                    unwind_px: pending.attribution.unwind.vwap(),
                    expected_edge_bps: pending.expected_edge_bps,
                    explicit_fees_usd: pending.leg1_fee_usd,
                    funding_net_bps: 0.0,
                    outcome,
                },
                inp.entropy_book,
                inp.lighter_book,
                inp.now_ms,
            );
            return Ok(SequentialAction::Hold {
                reason: "orphan_resolved",
            });
        }

        self.state = SequentialState::OrphanUnwindActive(pending);
        Ok(self.evaluate_active_orphan_unwind(
            inp.now_ms,
            MonotonicNs(self.last_monotonic_ns),
            inp.entropy_book,
            inp.lighter_book,
            inp.daily_loss,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_weight_every_fill_and_missing_component_keeps_vwap_unknown() {
        let q = |n| Decimal::new(n, 1);
        let mut fills =
            OrphanAttribution::new(SequentialLeg::Entropy, true, q(10), q(4), 100.into());
        fills.record(SequentialLeg::Lighter, q(2), 103.into());
        fills.record(SequentialLeg::Lighter, q(2), 101.into());
        assert_eq!((fills.hedge.qty, fills.hedge.vwap()), (q(8), 101.into()));
        fills.record(SequentialLeg::Entropy, q(1), Decimal::ZERO);
        fills.record(SequentialLeg::Entropy, q(1), 99.into());
        assert_eq!(
            (fills.unwind.qty, fills.unwind.vwap()),
            (q(2), Decimal::ZERO)
        );
    }
}
