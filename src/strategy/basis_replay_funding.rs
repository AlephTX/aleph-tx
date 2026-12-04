use super::*;
use crate::strategy::basis_core::FundingClockSample;

pub(super) struct ReplayCashLedger {
    pub(super) cash_usd: f64,
    pub(super) realized_pnl_usd: f64,
    pub(super) fees_usd: f64,
    pub(super) traded_notional_usd: f64,
}

pub(super) struct LegTouchFill {
    pub(super) is_buy: bool,
    pub(super) qty: Decimal,
    pub(super) exec_px: Decimal,
    pub(super) fee_bps: f64,
    pub(super) count_traded_notional: bool,
}

pub(super) fn fill_leg_at_touch(
    leg_pos: &mut Decimal,
    leg_cost_basis: &mut Decimal,
    ledger: &mut ReplayCashLedger,
    fill: LegTouchFill,
) -> Result<()> {
    let q_f = fill.qty.to_f64().context("qty overflow f64")?;
    let px_f = fill.exec_px.to_f64().context("price overflow f64")?;
    let notional = q_f * px_f;
    let fee = notional * (fill.fee_bps / 10_000.0);
    ensure!(
        fee.is_finite() && notional.is_finite(),
        "non-finite fill math"
    );
    ledger.fees_usd += fee;
    if fill.count_traded_notional {
        ledger.traded_notional_usd += notional;
    }

    let signed_delta = if fill.is_buy { fill.qty } else { -fill.qty };
    let prev = *leg_pos;
    if prev.is_zero() || (prev > Decimal::ZERO) == fill.is_buy {
        let next_abs = prev.abs() + fill.qty;
        if next_abs > Decimal::ZERO {
            *leg_cost_basis = (prev.abs() * (*leg_cost_basis) + fill.qty * fill.exec_px) / next_abs;
        }
        *leg_pos = prev + signed_delta;
    } else {
        let close_qty = fill.qty.min(prev.abs());
        let close_sign = if prev > Decimal::ZERO {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        let realized = (close_qty * (fill.exec_px - *leg_cost_basis) * close_sign)
            .to_f64()
            .context("realized PnL overflow")?;
        ledger.realized_pnl_usd += realized;
        *leg_pos = prev + signed_delta;
        if leg_pos.is_zero() {
            *leg_cost_basis = Decimal::ZERO;
        } else if (*leg_pos > Decimal::ZERO) != (prev > Decimal::ZERO) {
            *leg_cost_basis = fill.exec_px;
        }
    }

    let delta_cash = if fill.is_buy { -notional } else { notional };
    ledger.cash_usd += delta_cash - fee;
    Ok(())
}

/// Separate per-leg realized funding, settlement-currency provenance, and entry-time predicted carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FundingTimelineAttribution {
    pub primary_settlement_currency: String,
    pub hedge_settlement_currency: String,
    pub entry_predicted_carry_observations: u64,
    pub mean_entry_predicted_net_daily_carry_bps: Option<f64>,
    pub settlement_events: u64,
    pub primary_leg_realized_funding_usd: f64,
    pub hedge_leg_realized_funding_usd: f64,
    pub realized_funding_net_usd: f64,
    /// Keeps `BasisReplayReport::net_cash_usd` (`realized_pnl - fees`) backward-compatible.
    pub cash_includes_realized_funding: bool,
    pub net_cash_with_realized_funding_usd: f64,
}

#[derive(Debug, Clone)]
pub(super) struct FundingTimelineTracker {
    primary_settlement_currency: String,
    hedge_settlement_currency: String,
    periods_per_day: f64,
    entry_predicted_carry_sum_bps: f64,
    entry_predicted_carry_observations: u64,
    settlement_events: u64,
    primary_leg_realized_funding_usd: f64,
    hedge_leg_realized_funding_usd: f64,
    prev_next_settlement_ms: Option<u64>,
    last_settled_ms: Option<u64>,
    last_primary_funding_bps: Option<f64>,
    last_hedge_funding_bps: Option<f64>,
}

impl FundingTimelineTracker {
    pub(super) fn new(ext: Option<Track02ExtensionsConfig>) -> Self {
        let periods_per_day = ext.map_or(24.0, |e| e.effective_funding_periods_per_day());
        Self {
            primary_settlement_currency: "USD".to_owned(),
            hedge_settlement_currency: "USD".to_owned(),
            periods_per_day,
            entry_predicted_carry_sum_bps: 0.0,
            entry_predicted_carry_observations: 0,
            settlement_events: 0,
            primary_leg_realized_funding_usd: 0.0,
            hedge_leg_realized_funding_usd: 0.0,
            prev_next_settlement_ms: None,
            last_settled_ms: None,
            last_primary_funding_bps: None,
            last_hedge_funding_bps: None,
        }
    }

    pub(super) fn observe_entry_carry(
        &mut self,
        clock: Option<FundingClockSample>,
        is_primary_long: bool,
    ) {
        let Some(fc) = clock else {
            return;
        };
        let pred_day_bps = if let (Some(p_day), Some(h_day)) =
            (fc.primary_daily_carry_bps, fc.hedge_daily_carry_bps)
        {
            (p_day.is_finite() && h_day.is_finite()).then_some(if is_primary_long {
                h_day - p_day
            } else {
                p_day - h_day
            })
        } else if fc.carry_rates_synchronous
            && fc.primary_funding_bps_per_period.is_finite()
            && fc.hedge_funding_bps_per_period.is_finite()
        {
            let period = if is_primary_long {
                fc.hedge_funding_bps_per_period - fc.primary_funding_bps_per_period
            } else {
                fc.primary_funding_bps_per_period - fc.hedge_funding_bps_per_period
            };
            Some(period * self.periods_per_day)
        } else {
            None
        };
        if let Some(bps) = pred_day_bps {
            self.entry_predicted_carry_sum_bps += bps;
            self.entry_predicted_carry_observations += 1;
        }
    }

    pub(super) fn on_frame(
        &mut self,
        now_ms: u64,
        clock: Option<FundingClockSample>,
        inv_primary: Decimal,
        inv_hedge: Decimal,
        pm: f64,
        hm: f64,
    ) {
        if let Some(target_ms) = self.prev_next_settlement_ms
            && target_ms > 0
            && now_ms >= target_ms
            && self.last_settled_ms != Some(target_ms)
        {
            self.last_settled_ms = Some(target_ms);
            if inv_primary != Decimal::ZERO || inv_hedge != Decimal::ZERO {
                let p_bps = self
                    .last_primary_funding_bps
                    .or_else(|| {
                        clock
                            .map(|c| c.primary_funding_bps_per_period)
                            .filter(|v| v.is_finite())
                    })
                    .unwrap_or(0.0);
                let h_bps = self
                    .last_hedge_funding_bps
                    .or_else(|| {
                        clock
                            .map(|c| c.hedge_funding_bps_per_period)
                            .filter(|v| v.is_finite())
                    })
                    .unwrap_or(0.0);
                self.primary_leg_realized_funding_usd +=
                    -inv_primary.to_f64().unwrap_or(0.0) * pm * (p_bps / 10_000.0);
                self.hedge_leg_realized_funding_usd +=
                    -inv_hedge.to_f64().unwrap_or(0.0) * hm * (h_bps / 10_000.0);
                self.settlement_events += 1;
            }
        }
        if let Some(fc) = clock {
            if fc.primary_funding_bps_per_period.is_finite() {
                self.last_primary_funding_bps = Some(fc.primary_funding_bps_per_period);
            }
            if fc.hedge_funding_bps_per_period.is_finite() {
                self.last_hedge_funding_bps = Some(fc.hedge_funding_bps_per_period);
            }
            if fc.next_settlement_ms > now_ms {
                self.prev_next_settlement_ms = Some(fc.next_settlement_ms);
            }
        }
    }

    pub(super) fn finalize(&self, net_cash_usd: f64) -> Option<FundingTimelineAttribution> {
        if self.entry_predicted_carry_observations == 0 && self.settlement_events == 0 {
            return None;
        }
        let realized_net =
            self.primary_leg_realized_funding_usd + self.hedge_leg_realized_funding_usd;
        Some(FundingTimelineAttribution {
            primary_settlement_currency: self.primary_settlement_currency.clone(),
            hedge_settlement_currency: self.hedge_settlement_currency.clone(),
            entry_predicted_carry_observations: self.entry_predicted_carry_observations,
            mean_entry_predicted_net_daily_carry_bps: (self.entry_predicted_carry_observations > 0)
                .then(|| {
                    self.entry_predicted_carry_sum_bps
                        / (self.entry_predicted_carry_observations as f64)
                }),
            settlement_events: self.settlement_events,
            primary_leg_realized_funding_usd: self.primary_leg_realized_funding_usd,
            hedge_leg_realized_funding_usd: self.hedge_leg_realized_funding_usd,
            realized_funding_net_usd: realized_net,
            cash_includes_realized_funding: false,
            net_cash_with_realized_funding_usd: net_cash_usd + realized_net,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_clock(next_ms: u64, p_bps: f64, h_bps: f64) -> FundingClockSample {
        FundingClockSample {
            next_settlement_ms: next_ms,
            primary_funding_bps_per_period: p_bps,
            hedge_funding_bps_per_period: h_bps,
            primary_daily_carry_bps: Some(p_bps * 24.0),
            hedge_daily_carry_bps: Some(h_bps * 24.0),
            carry_rates_synchronous: true,
        }
    }

    #[test]
    fn crossing_settlement_records_per_leg_cashflow_distinct_from_entry_carry() {
        let mut trk = FundingTimelineTracker::new(None);
        let clk_entry = mk_clock(1_000, 1.0, 3.0);
        // Long primary, short hedge -> predicted carry = (3.0 - 1.0) * 24 = +48 bps/day.
        trk.on_frame(
            900,
            Some(clk_entry),
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        trk.observe_entry_carry(Some(clk_entry), true);
        // Active period rate before crossing settlement (950 -> 1000) changes to p=2bp, h=5bp.
        let clk_active = mk_clock(1_000, 2.0, 5.0);
        trk.on_frame(
            950,
            Some(clk_active),
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        // Cross 1_000 with next period clock rotating to 2_000 and new rate (-1, -2):
        let clk_next = mk_clock(2_000, -1.0, -2.0);
        trk.on_frame(
            1_005,
            Some(clk_next),
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let attr = trk.finalize(1.25).expect("funding attribution present");
        assert_eq!(attr.primary_settlement_currency, "USD");
        assert_eq!(attr.hedge_settlement_currency, "USD");
        assert_eq!(attr.entry_predicted_carry_observations, 1);
        assert!((attr.mean_entry_predicted_net_daily_carry_bps.unwrap() - 48.0).abs() < 1e-9);
        assert_eq!(attr.settlement_events, 1);
        // +1 primary @ $100 pays 2bp -> -$0.02; -1 hedge @ $100 receives 5bp -> +$0.05; net = +$0.03.
        assert!((attr.primary_leg_realized_funding_usd - (-0.02)).abs() < 1e-9);
        assert!((attr.hedge_leg_realized_funding_usd - 0.05).abs() < 1e-9);
        assert!((attr.realized_funding_net_usd - 0.03).abs() < 1e-9);
        assert!(!attr.cash_includes_realized_funding);
        assert!((attr.net_cash_with_realized_funding_usd - 1.28).abs() < 1e-9);
    }

    #[test]
    fn crossing_settlement_while_flat_records_zero_funding() {
        let mut trk = FundingTimelineTracker::new(None);
        let clk1 = mk_clock(1_000, 2.0, 5.0);
        trk.on_frame(900, Some(clk1), Decimal::ZERO, Decimal::ZERO, 100.0, 100.0);
        let clk2 = mk_clock(2_000, 1.0, 1.0);
        trk.on_frame(
            1_010,
            Some(clk2),
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        assert!(trk.finalize(0.0).is_none());
    }
}
