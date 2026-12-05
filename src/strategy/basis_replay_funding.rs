use super::*;
use crate::strategy::basis_core::FundingClockSample;
use std::collections::{BTreeMap, BTreeSet};

#[path = "basis_replay_passive_funding.rs"]
mod passive_funding;
use passive_funding::PassiveFundingTiming;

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

/// Authoritative settled funding observation for one replay leg at its exact settlement timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct LegSettledFunding {
    pub at_ms: u64,
    pub rate: Decimal,
    pub oracle_price: Decimal,
    pub settlement_currency: String,
    pub pricing_basis: String,
    pub witness: Option<crate::strategy::relative_value::WitnessedSettlement>,
}

/// Separate per-leg realized funding, settlement-currency provenance, and entry-time predicted carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FundingTimelineAttribution {
    pub primary_settlement_currency: String,
    pub hedge_settlement_currency: String,
    #[serde(default)]
    pub primary_pricing_basis: String,
    #[serde(default)]
    pub hedge_pricing_basis: String,
    pub entry_predicted_carry_observations: u64,
    pub mean_entry_predicted_net_daily_carry_bps: Option<f64>,
    pub settlement_events: u64,
    #[serde(default)]
    pub primary_settlement_events: u64,
    #[serde(default)]
    pub hedge_settlement_events: u64,
    pub primary_leg_realized_funding_usd: f64,
    pub hedge_leg_realized_funding_usd: f64,
    pub realized_funding_net_usd: f64,
    /// Upper end of the booked funding interval; older reports have no recorded upper bound.
    #[serde(default)]
    pub realized_funding_net_upper_usd: Option<f64>,
    #[serde(default)]
    pub unverified_settlement_slots: u64,
    #[serde(default)]
    pub unverified_forecast_funding_estimate_usd: f64,
    /// Keeps `BasisReplayReport::net_cash_usd` (`realized_pnl - fees`) backward-compatible.
    pub cash_includes_realized_funding: bool,
    pub net_cash_with_realized_funding_usd: f64,
}

#[derive(Debug, Clone)]
pub(super) struct FundingTimelineTracker {
    primary_settlement_currency: String,
    hedge_settlement_currency: String,
    primary_pricing_basis: String,
    hedge_pricing_basis: String,
    periods_per_day: f64,
    entry_predicted_carry_sum_bps: f64,
    entry_predicted_carry_observations: u64,
    settlement_events: u64,
    primary_settlement_events: u64,
    hedge_settlement_events: u64,
    primary_leg_realized_funding_usd: f64,
    hedge_leg_realized_funding_usd: f64,
    funding_range_width_usd: f64,
    prev_next_settlement_ms: Option<u64>,
    last_forecast_slot_ms: Option<u64>,
    held_without_funding_clock: bool,
    last_primary_funding_bps: Option<f64>,
    last_hedge_funding_bps: Option<f64>,
    settled_primary_ms: BTreeSet<u64>,
    settled_hedge_ms: BTreeSet<u64>,
    seen_authoritative_primary_ms: BTreeSet<u64>,
    seen_authoritative_hedge_ms: BTreeSet<u64>,
    unverified_slot_estimates: BTreeMap<u64, (Option<f64>, Option<f64>)>,
    passive_funding: Option<PassiveFundingTiming>,
    /// Chronological inventory transitions `(ts_ms, is_post_action, inv_primary, inv_hedge)`.
    pos_timeline: Vec<(u64, bool, Decimal, Decimal)>,
}

impl FundingTimelineTracker {
    pub(super) fn new(ext: Option<Track02ExtensionsConfig>) -> Self {
        let periods_per_day = ext.map_or(24.0, |e| e.effective_funding_periods_per_day());
        Self {
            primary_settlement_currency: "UNKNOWN".to_owned(),
            hedge_settlement_currency: "UNKNOWN".to_owned(),
            primary_pricing_basis: String::new(),
            hedge_pricing_basis: String::new(),
            periods_per_day,
            entry_predicted_carry_sum_bps: 0.0,
            entry_predicted_carry_observations: 0,
            settlement_events: 0,
            primary_settlement_events: 0,
            hedge_settlement_events: 0,
            primary_leg_realized_funding_usd: 0.0,
            hedge_leg_realized_funding_usd: 0.0,
            funding_range_width_usd: 0.0,
            prev_next_settlement_ms: None,
            last_forecast_slot_ms: None,
            held_without_funding_clock: false,
            last_primary_funding_bps: None,
            last_hedge_funding_bps: None,
            settled_primary_ms: BTreeSet::new(),
            settled_hedge_ms: BTreeSet::new(),
            seen_authoritative_primary_ms: BTreeSet::new(),
            seen_authoritative_hedge_ms: BTreeSet::new(),
            unverified_slot_estimates: BTreeMap::new(),
            passive_funding: ext
                .filter(|e| e.leg1_passive_wait_ms > 0)
                .map(|_| Default::default()),
            pos_timeline: vec![(0, false, Decimal::ZERO, Decimal::ZERO)],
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

    fn record_pos_point(
        &mut self,
        ts_ms: u64,
        is_post_action: bool,
        inv_p: Decimal,
        inv_h: Decimal,
    ) {
        let changed = self
            .pos_timeline
            .last()
            .is_none_or(|&(_, _, lp, lh)| lp != inv_p || lh != inv_h);
        if changed {
            self.pos_timeline
                .push((ts_ms, is_post_action, inv_p, inv_h));
        }
    }

    fn inv_at_settlement(
        &self,
        at_ms: u64,
        fallback_p: Decimal,
        fallback_h: Decimal,
    ) -> (Decimal, Decimal) {
        self.pos_timeline
            .iter()
            .rfind(|&&(ts, is_post, _, _)| ts < at_ms || (ts == at_ms && !is_post))
            .map_or((fallback_p, fallback_h), |&(_, _, p, h)| (p, h))
    }

    fn settle_leg_for_side(
        &mut self,
        is_primary: bool,
        inv_leg: Decimal,
        s: &LegSettledFunding,
    ) -> bool {
        let seen = if is_primary {
            &mut self.settled_primary_ms
        } else {
            &mut self.settled_hedge_ms
        };
        if !seen.insert(s.at_ms) || inv_leg == Decimal::ZERO {
            return false;
        }
        let (low, high) = if let Some(witness) = s.witness {
            witness.cash_bounds(inv_leg)
        } else {
            let exact = -inv_leg * s.oracle_price * s.rate;
            (exact, exact)
        };
        let cash = low.to_f64().expect("decimal fits in f64");
        self.funding_range_width_usd += high.to_f64().expect("decimal fits in f64") - cash;
        let (realized_usd, leg_events, currency_out, basis_out) = if is_primary {
            (
                &mut self.primary_leg_realized_funding_usd,
                &mut self.primary_settlement_events,
                &mut self.primary_settlement_currency,
                &mut self.primary_pricing_basis,
            )
        } else {
            (
                &mut self.hedge_leg_realized_funding_usd,
                &mut self.hedge_settlement_events,
                &mut self.hedge_settlement_currency,
                &mut self.hedge_pricing_basis,
            )
        };
        *realized_usd += cash;
        *leg_events += 1;
        self.settlement_events += 1;
        if !s.settlement_currency.is_empty()
            && !s.settlement_currency.eq_ignore_ascii_case("UNKNOWN")
        {
            *currency_out = s.settlement_currency.clone();
        }
        if !s.pricing_basis.is_empty() {
            *basis_out = s.pricing_basis.clone();
        }
        true
    }

    fn mark_authoritative_and_reconcile(&mut self, is_primary: bool, at_ms: u64) {
        if is_primary {
            self.seen_authoritative_primary_ms.insert(at_ms);
        } else {
            self.seen_authoritative_hedge_ms.insert(at_ms);
        }
        if let Some((p_est, h_est)) = self.unverified_slot_estimates.get_mut(&at_ms) {
            if is_primary {
                *p_est = None;
            } else {
                *h_est = None;
            }
            if p_est.is_none() && h_est.is_none() {
                self.unverified_slot_estimates.remove(&at_ms);
            }
        }
    }

    /// Reconcile funding using strictly pre-trade inventory for `now_ms`, using authoritative
    /// per-leg settlements at settled rate and oracle/mark price. Forecast-only boundary crossings
    /// never pollute realized funding fields.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_frame_pre_action(
        &mut self,
        now_ms: u64,
        clock: Option<FundingClockSample>,
        leg_settlements: &[Vec<LegSettledFunding>; 2],
        inv_primary: Decimal,
        inv_hedge: Decimal,
        pm: f64,
        hm: f64,
    ) {
        self.record_pos_point(now_ms, false, inv_primary, inv_hedge);
        // A forecast received now cannot prove which boundaries occurred while inventory was held.
        if (!inv_primary.is_zero() || !inv_hedge.is_zero())
            && self
                .prev_next_settlement_ms
                .is_none_or(|next| next < now_ms)
        {
            self.held_without_funding_clock = true;
        }

        for s in &leg_settlements[0] {
            if s.at_ms > 0 && s.at_ms <= now_ms {
                self.mark_authoritative_and_reconcile(true, s.at_ms);
                let (inv_p, _) = self.inv_at_settlement(s.at_ms, inv_primary, inv_hedge);
                let _ = self.settle_leg_for_side(true, inv_p, s);
            }
        }
        for s in &leg_settlements[1] {
            if s.at_ms > 0 && s.at_ms <= now_ms {
                self.mark_authoritative_and_reconcile(false, s.at_ms);
                let (_, inv_h) = self.inv_at_settlement(s.at_ms, inv_primary, inv_hedge);
                let _ = self.settle_leg_for_side(false, inv_h, s);
            }
        }

        if let Some(target_ms) = self.prev_next_settlement_ms
            && target_ms > 0
            && now_ms >= target_ms
            && self.last_forecast_slot_ms != Some(target_ms)
        {
            self.last_forecast_slot_ms = Some(target_ms);
            let (inv_p, inv_h) = self.inv_at_settlement(target_ms, inv_primary, inv_hedge);
            let p_needs =
                inv_p != Decimal::ZERO && !self.seen_authoritative_primary_ms.contains(&target_ms);
            let h_needs =
                inv_h != Decimal::ZERO && !self.seen_authoritative_hedge_ms.contains(&target_ms);
            if p_needs || h_needs {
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
                let p_est =
                    p_needs.then(|| -inv_p.to_f64().unwrap_or(0.0) * pm * (p_bps / 10_000.0));
                let h_est =
                    h_needs.then(|| -inv_h.to_f64().unwrap_or(0.0) * hm * (h_bps / 10_000.0));
                self.unverified_slot_estimates
                    .insert(target_ms, (p_est, h_est));
            }
        }

        if let Some(fc) = clock {
            if fc.primary_funding_bps_per_period.is_finite() {
                self.last_primary_funding_bps = Some(fc.primary_funding_bps_per_period);
            }
            if fc.hedge_funding_bps_per_period.is_finite() {
                self.last_hedge_funding_bps = Some(fc.hedge_funding_bps_per_period);
            }
            if fc.next_settlement_ms > now_ms
                && self
                    .prev_next_settlement_ms
                    .is_none_or(|prior| prior <= now_ms || fc.next_settlement_ms <= prior)
            {
                self.prev_next_settlement_ms = Some(fc.next_settlement_ms);
                if let Some(passive) = &mut self.passive_funding {
                    passive.observe_schedule(now_ms, fc.next_settlement_ms);
                }
            }
        }
    }

    pub(super) fn on_frame_post_action(
        &mut self,
        now_ms: u64,
        inv_primary: Decimal,
        inv_hedge: Decimal,
    ) {
        self.record_pos_point(now_ms, true, inv_primary, inv_hedge);
    }

    #[inline]
    pub(super) fn realized_funding_net_usd(&self) -> f64 {
        self.primary_leg_realized_funding_usd + self.hedge_leg_realized_funding_usd
    }

    pub(super) fn evidence_complete(&self) -> bool {
        !self.held_without_funding_clock && self.unverified_count() == 0
    }

    pub(super) fn finalize(&self, net_cash_usd: f64) -> Option<FundingTimelineAttribution> {
        let unverified_slots = self.unverified_count();
        if self.entry_predicted_carry_observations == 0
            && self.settlement_events == 0
            && unverified_slots == 0
        {
            return None;
        }
        let unverified_est: f64 = self
            .unverified_slot_estimates
            .values()
            .map(|(p, h)| p.unwrap_or(0.0) + h.unwrap_or(0.0))
            .sum();
        let realized_net =
            self.primary_leg_realized_funding_usd + self.hedge_leg_realized_funding_usd;
        Some(FundingTimelineAttribution {
            primary_settlement_currency: self.primary_settlement_currency.clone(),
            hedge_settlement_currency: self.hedge_settlement_currency.clone(),
            primary_pricing_basis: self.primary_pricing_basis.clone(),
            hedge_pricing_basis: self.hedge_pricing_basis.clone(),
            entry_predicted_carry_observations: self.entry_predicted_carry_observations,
            mean_entry_predicted_net_daily_carry_bps: (self.entry_predicted_carry_observations > 0)
                .then(|| {
                    self.entry_predicted_carry_sum_bps
                        / (self.entry_predicted_carry_observations as f64)
                }),
            settlement_events: self.settlement_events,
            primary_settlement_events: self.primary_settlement_events,
            hedge_settlement_events: self.hedge_settlement_events,
            primary_leg_realized_funding_usd: self.primary_leg_realized_funding_usd,
            hedge_leg_realized_funding_usd: self.hedge_leg_realized_funding_usd,
            realized_funding_net_usd: realized_net,
            realized_funding_net_upper_usd: Some(realized_net + self.funding_range_width_usd),
            unverified_settlement_slots: unverified_slots,
            unverified_forecast_funding_estimate_usd: unverified_est,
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

    fn mk_settled(at_ms: u64, rate_bps: &str, oracle_px: &str) -> LegSettledFunding {
        let rate = Decimal::from_str_exact(rate_bps).unwrap() / Decimal::new(10_000, 0);
        LegSettledFunding {
            at_ms,
            rate,
            oracle_price: Decimal::from_str_exact(oracle_px).unwrap(),
            settlement_currency: "USD".to_owned(),
            pricing_basis: "settled_oracle".to_owned(),
            witness: None,
        }
    }

    include!("basis_replay_funding_coverage_tests.rs");

    #[test]
    fn crossing_settlement_records_settled_oracle_cashflow_distinct_from_forecast() {
        let mut trk = FundingTimelineTracker::new(None);
        let clk_entry = mk_clock(1_000, 1.0, 3.0);
        trk.on_frame_pre_action(
            900,
            Some(clk_entry),
            &[vec![], vec![]],
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        trk.observe_entry_carry(Some(clk_entry), true);
        // Enter before settlement: +1 primary, -1 hedge.
        trk.on_frame_post_action(950, Decimal::ONE, -Decimal::ONE);
        let clk_next = mk_clock(2_000, -1.0, -2.0);
        let s_p = vec![mk_settled(1_000, "2.0", "105.0")];
        let s_h = vec![mk_settled(1_000, "5.0", "105.0")];
        trk.on_frame_pre_action(
            1_000,
            Some(clk_next),
            &[s_p, s_h],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let attr = trk.finalize(1.25).expect("funding attribution present");
        assert_eq!(attr.settlement_events, 2);
        assert_eq!(attr.primary_settlement_events, 1);
        assert_eq!(attr.hedge_settlement_events, 1);
        assert_eq!(attr.primary_pricing_basis, "settled_oracle");
        // Uses oracle_price ($105), NOT mid ($100): -1*105*2bp = -0.021, +1*105*5bp = +0.0525.
        assert!((attr.primary_leg_realized_funding_usd - (-0.021)).abs() < 1e-9);
        assert!((attr.hedge_leg_realized_funding_usd - 0.0525).abs() < 1e-9);
        assert!((attr.realized_funding_net_usd - 0.0315).abs() < 1e-9);
        assert_eq!(attr.unverified_settlement_slots, 0);
        assert!((attr.net_cash_with_realized_funding_usd - 1.2815).abs() < 1e-9);
    }

    #[test]
    fn witnessed_funding_books_lower_cash_for_long_and_short_positions() {
        let witness = crate::strategy::relative_value::WitnessedSettlement {
            at_ms: 1_000,
            exchange_time_ms: 1_001,
            rate: Decimal::new(1, 4),
            long_cash_low_per_base: Decimal::new(-3, 2),
            long_cash_high_per_base: Decimal::new(-1, 2),
        };
        let mut payment = mk_settled(1_000, "1.0", "100.0");
        payment.witness = Some(witness);
        payment.pricing_basis = "witnessed_cash".to_owned();
        for (qty, expected_low, expected_high) in
            [(Decimal::TWO, -0.06, -0.02), (-Decimal::TWO, 0.02, 0.06)]
        {
            let mut trk = FundingTimelineTracker::new(None);
            trk.on_frame_post_action(900, qty, Decimal::ZERO);
            trk.on_frame_pre_action(
                1_001,
                None,
                &[vec![payment.clone()], vec![]],
                qty,
                Decimal::ZERO,
                100.0,
                100.0,
            );
            let reported = trk.finalize(0.0).unwrap();
            assert!((reported.net_cash_with_realized_funding_usd - expected_low).abs() < 1e-12);
            assert!(
                (reported.realized_funding_net_upper_usd.unwrap() - expected_high).abs() < 1e-12
            );
        }
    }

    #[test]
    fn missing_settled_evidence_keeps_realized_funding_zero_even_when_forecast_crosses() {
        let mut trk = FundingTimelineTracker::new(None);
        trk.on_frame_pre_action(
            900,
            Some(mk_clock(1_000, 10.0, 30.0)),
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        trk.on_frame_pre_action(
            1_010,
            Some(mk_clock(2_000, 0.0, 0.0)),
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let attr = trk.finalize(1.0).expect("diagnostic slot recorded");
        assert_eq!(attr.settlement_events, 0);
        assert_eq!(attr.realized_funding_net_usd, 0.0);
        assert_eq!(attr.unverified_settlement_slots, 1);
        assert!(attr.unverified_forecast_funding_estimate_usd.abs() > 0.0);
        assert!((attr.net_cash_with_realized_funding_usd - 1.0).abs() < 1e-9);
    }

    #[test]
    fn flat_at_settlement_followed_by_entry_produces_zero_funding() {
        let mut trk = FundingTimelineTracker::new(None);
        // Flat through t=2000 settlement, then enter at t=2100.
        trk.on_frame_pre_action(
            1_900,
            None,
            &[vec![], vec![]],
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        trk.on_frame_pre_action(
            2_000,
            None,
            &[vec![mk_settled(2_000, "30.0", "100.0")], vec![]],
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        trk.on_frame_post_action(2_100, Decimal::ONE, -Decimal::ONE);
        assert!(trk.finalize(0.0).is_none());

        // Even if late settlement record at_ms=2000 arrives at t=2100 after post_action entry:
        let mut trk2 = FundingTimelineTracker::new(None);
        trk2.on_frame_pre_action(
            2_000,
            None,
            &[vec![], vec![]],
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        trk2.on_frame_post_action(2_050, Decimal::ONE, -Decimal::ONE);
        trk2.on_frame_pre_action(
            2_100,
            None,
            &[vec![mk_settled(2_000, "30.0", "100.0")], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        assert!(trk2.finalize(0.0).is_none());
    }

    #[test]
    fn async_leg_settlements_settle_independently_by_leg_inventory_and_timestamp() {
        let mut trk = FundingTimelineTracker::new(None);
        // Open before primary settlement at 1000, close before hedge settlement at 2000.
        trk.on_frame_pre_action(
            900,
            None,
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        trk.on_frame_pre_action(
            1_000,
            None,
            &[vec![mk_settled(1_000, "-10.0", "100.0")], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        trk.on_frame_post_action(1_500, Decimal::ZERO, Decimal::ZERO);
        trk.on_frame_pre_action(
            2_000,
            None,
            &[vec![], vec![mk_settled(2_000, "30.0", "100.0")]],
            Decimal::ZERO,
            Decimal::ZERO,
            100.0,
            100.0,
        );
        let attr = trk.finalize(0.0).unwrap();
        assert_eq!(attr.primary_settlement_events, 1);
        assert_eq!(attr.hedge_settlement_events, 0);
        // Long +1 primary @ -10bp on $100 oracle = +$0.10; hedge was closed at 1500 so $0.
        assert!((attr.primary_leg_realized_funding_usd - 0.10).abs() < 1e-9);
        assert_eq!(attr.hedge_leg_realized_funding_usd, 0.0);
    }

    #[test]
    fn delayed_settlement_reconciles_prior_unverified_slot_without_double_count() {
        let mut trk = FundingTimelineTracker::new(None);
        trk.on_frame_pre_action(
            900,
            Some(mk_clock(1_000, 10.0, 30.0)),
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        // Cross slot 1_000 before authoritative evidence arrives -> initially unverified, UNKNOWN currency.
        trk.on_frame_pre_action(
            1_005,
            Some(mk_clock(2_000, 0.0, 0.0)),
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let mid_attr = trk.finalize(0.0).expect("initial unverified slot");
        assert_eq!(mid_attr.unverified_settlement_slots, 1);
        assert_eq!(mid_attr.primary_settlement_currency, "UNKNOWN");
        assert_eq!(mid_attr.hedge_settlement_currency, "UNKNOWN");

        // Late authoritative evidence for slot 1_000 arrives at 1_028ms -> settles realized and clears unverified.
        trk.on_frame_pre_action(
            1_028,
            None,
            &[
                vec![mk_settled(1_000, "2.0", "105.0")],
                vec![mk_settled(1_000, "5.0", "105.0")],
            ],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let attr = trk.finalize(0.0).expect("reconciled funding");
        assert_eq!(attr.settlement_events, 2);
        assert_eq!(attr.unverified_settlement_slots, 0);
        assert_eq!(attr.unverified_forecast_funding_estimate_usd, 0.0);
        assert!((attr.realized_funding_net_usd - 0.0315).abs() < 1e-9);
    }

    #[test]
    fn earlier_settlement_on_same_frame_does_not_suppress_new_unverified_slot() {
        let mut trk = FundingTimelineTracker::new(None);
        trk.on_frame_post_action(900, Decimal::ONE, -Decimal::ONE);
        trk.on_frame_pre_action(
            1_900,
            Some(mk_clock(2_000, 10.0, 30.0)),
            &[vec![], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        // On frame 2_000, only an earlier slot (1_000) settles; slot 2_000 itself has no settled evidence.
        trk.on_frame_pre_action(
            2_000,
            None,
            &[vec![mk_settled(1_000, "-10.0", "100.0")], vec![]],
            Decimal::ONE,
            -Decimal::ONE,
            100.0,
            100.0,
        );
        let attr = trk
            .finalize(0.0)
            .expect("both realized 1000 and unverified 2000");
        assert_eq!(attr.primary_settlement_events, 1);
        assert_eq!(attr.unverified_settlement_slots, 1);
        assert!((attr.realized_funding_net_usd - 0.10).abs() < 1e-9);
        assert!(attr.unverified_forecast_funding_estimate_usd.abs() > 0.0);
    }

    #[test]
    fn resolves_venue_pair_and_tape_settlement_currencies() {
        assert_eq!(
            super::same_kernel_helpers::settlement_currencies_from_venue_pair("entropy_x_lighter"),
            ["USDC".to_owned(), "USDC".to_owned()]
        );
        assert_eq!(
            super::same_kernel_helpers::settlement_currencies_from_venue_pair("trade_xyz-lighter"),
            ["USDC".to_owned(), "USDC".to_owned()]
        );
        assert_eq!(
            super::same_kernel_helpers::settlement_currencies_from_venue_pair(
                "arcus_x_lighter_robinhood"
            ),
            ["USDG".to_owned(), "USDG".to_owned()]
        );
        assert_eq!(
            super::same_kernel_helpers::extract_tape_settlement_currencies(Path::new(
                "examples/crypto_funding_paper.json"
            )),
            ["USDC".to_owned(), "USDC".to_owned()]
        );
    }
}
