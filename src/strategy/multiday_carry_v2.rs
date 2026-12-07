//! Multi-Day Funding & Basis Carry V2 (`P1-E4` scalable Track 02 engine).
//!
//! Incorporates mandated risk & causality controls:
//!   - `L1`: Static 2024–2028 NYSE/Nasdaq holiday & 13:00 ET half-day calendar (`rwa_calendar`);
//!   - `L2`: Per-leg isolated collateral + scalar MMR + synchronized dual-leg partial deleveraging
//!     (`buffer < 15% -> restore >= 25%`) + Cohort-1 `2*P95` stressed exit spread;
//!   - Asynchronous per-leg `(interval_ms[2], offset_ms[2])` witnessed settlement + `±Δ_settle` guard;
//!   - Rolling median + N-period consecutive persistence gate + `validate()` positive lag floor;
//!   - `L5`: Trade-level MAE / MFE / EndTradeDrawdown attribution with exact cash identity reconciliation.

#[path = "multiday_carry_v2_types.rs"]
mod types;
pub use types::*;

use crate::strategy::multiday_carry::TenHourCarryCheckpoint;
use crate::strategy::rwa_calendar::{DEFAULT_MULTI_DAY_GAP_MS, is_in_rwa_pre_close_flatten_window};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;

#[inline]
fn slot_index(ms: u64, interval: u64, offset: u64) -> u128 {
    (u128::from(ms) + u128::from(interval - offset)) / u128::from(interval)
}

fn decimal_median(vals: &[Decimal]) -> Decimal {
    let mut s = vals.to_vec();
    s.sort();
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / Decimal::from(2)
    }
}

fn sample_std_bps(vals: &[Decimal]) -> Decimal {
    if vals.len() < 2 {
        return Decimal::ZERO;
    }
    let fvals: Vec<f64> = vals.iter().filter_map(|d| (*d * BPS).to_f64()).collect();
    if fvals.len() < 2 {
        return Decimal::ZERO;
    }
    let mean = fvals.iter().sum::<f64>() / (fvals.len() as f64);
    let var = fvals.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / ((fvals.len() - 1) as f64);
    Decimal::from_f64_retain(var.sqrt()).unwrap_or(Decimal::ZERO)
}

#[allow(clippy::too_many_arguments)]
fn post_reduction_ok(
    leg_cap: [Decimal; 2],
    leg_realized: [Decimal; 2],
    leg_funding: [Decimal; 2],
    leg_fees: [Decimal; 2],
    leg_spread: [Decimal; 2],
    entry_px: [Decimal; 2],
    cur_px: [Decimal; 2],
    fx: [Decimal; 2],
    q_init: [Decimal; 2],
    open_frac: Decimal,
    delta_frac: Decimal,
    mmr: [Decimal; 2],
    exit_fee_bps: [Decimal; 2],
    stressed_spread_bps: Decimal,
) -> bool {
    let rem_frac = (open_frac - delta_frac).max(Decimal::ZERO);
    let target = if rem_frac == Decimal::ZERO {
        Decimal::ZERO
    } else {
        CARRY_V2_LIQ_BUFFER_TARGET
    };
    for i in 0..2 {
        let q_slice = q_init[i] * delta_frac;
        let q_rem = q_init[i] * rem_frac;
        let dpnl = q_slice * (cur_px[i] - entry_px[i]) * fx[i];
        let upnl = q_rem * (cur_px[i] - entry_px[i]) * fx[i];
        let dfee = cur_px[i] * fx[i] * q_slice.abs() * exit_fee_bps[i] / BPS;
        let dspr =
            cur_px[i] * fx[i] * q_slice.abs() * (stressed_spread_bps / Decimal::from(2)) / BPS;
        let eq = leg_cap[i] + leg_realized[i] + dpnl + upnl + leg_funding[i]
            - leg_fees[i]
            - dfee
            - leg_spread[i]
            - dspr;
        let mm = q_rem.abs() * cur_px[i] * fx[i] * mmr[i];
        if rem_frac > Decimal::ZERO && (eq <= Decimal::ZERO || (eq - mm) / eq < target) {
            return false;
        }
    }
    true
}

impl MultiDayCarryV2Scenario {
    pub fn cash_components_reconcile(report: &MultiDayCarryV2Report) -> bool {
        let expected =
            report.capital_usd + report.price_pnl_usd + report.witnessed_funding_cash_usd
                - report.fees_usd
                - report.exit_spread_cost_usd;
        (expected - report.terminal_equity_usd).abs() <= Decimal::from_parts(1, 0, 0, false, 6)
    }

    pub fn evaluate(&self) -> Result<MultiDayCarryV2Report> {
        self.config.validate()?;
        ensure!(!self.frames.is_empty(), "carry V2 frames empty");

        let cutoff = self
            .config
            .decision_start_ms
            .saturating_sub(self.config.min_publication_lag_ms);
        let mut causal_prior = BTreeMap::new();
        for s in self
            .prior_settlements
            .iter()
            .filter(|s| s.settled_at_ms <= cutoff)
        {
            let entry = causal_prior.entry(s.settled_at_ms).or_insert(s.rate_diff);
            ensure!(*entry == s.rate_diff, "conflicting causal prior settlement");
        }
        ensure!(
            causal_prior.len() >= self.config.persistence_min_consecutive_slots,
            "insufficient causal prior settlements for persistence gate"
        );
        let prior_vec: Vec<Decimal> = causal_prior.values().copied().collect();
        let median_diff = decimal_median(&prior_vec);
        let median_diff_bps = median_diff * BPS;
        let slow_idx =
            usize::from(self.config.funding_intervals_ms[1] > self.config.funding_intervals_ms[0]);
        let slots_per_10h = u64::try_from(
            slot_index(
                self.config.decision_start_ms + UNIT_MS,
                self.config.funding_intervals_ms[slow_idx],
                self.config.funding_offsets_ms[slow_idx],
            ) - slot_index(
                self.config.decision_start_ms,
                self.config.funding_intervals_ms[slow_idx],
                self.config.funding_offsets_ms[slow_idx],
            ),
        )?
        .max(1);
        let forecast_10h_bps = median_diff_bps * Decimal::from(slots_per_10h);
        let campaign_ms = self.config.end_ms - self.config.decision_start_ms;
        let fixed_infra_usd = self.config.fixed_overhead_usd_per_day * Decimal::from(campaign_ms)
            / Decimal::from(DAY_MS);

        let build_flat =
            |sign: i32, confirmed: usize, reason: CarryV2ExitReason, status: &'static str| {
                MultiDayCarryV2Report {
                    subtrack: "multiday_funding_carry_v2",
                    market: self.config.market.clone(),
                    legs: self.config.legs.clone(),
                    status,
                    frozen_leg0_sign: sign,
                    median_prior_rate_diff_bps: median_diff_bps,
                    pre_window_ten_hour_forecast_bps: forecast_10h_bps,
                    persistence_slots_confirmed: confirmed,
                    entered: false,
                    exit_reason: reason,
                    effective_leg_notional_usd: Decimal::ZERO,
                    base_quantity: Decimal::ZERO,
                    terminal_open_fraction: Decimal::ZERO,
                    deleveraging_events: 0,
                    min_leg_liq_buffer_observed: Decimal::ONE,
                    capital_usd: self.config.capital_usd,
                    price_pnl_usd: Decimal::ZERO,
                    witnessed_funding_cash_usd: Decimal::ZERO,
                    fees_usd: Decimal::ZERO,
                    exit_spread_cost_usd: Decimal::ZERO,
                    terminal_equity_usd: self.config.capital_usd,
                    net_variable_pnl_usd: Decimal::ZERO,
                    fixed_infra_usd,
                    net_all_in_pnl_usd: -fixed_infra_usd,
                    max_drawdown_usd: Decimal::ZERO,
                    mae_usd: Decimal::ZERO,
                    mfe_usd: Decimal::ZERO,
                    end_trade_drawdown_usd: Decimal::ZERO,
                    expected_leg_slots: [0, 0],
                    witnessed_leg_slots: [0, 0],
                    missing_leg_slots: [0, 0],
                    funding_witness_complete: true,
                    cash_identity_reconciled: true,
                    ten_hour_checkpoints: Vec::new(),
                }
            };

        if let Some(max_vol) = self.config.max_prior_vol_bps
            && sample_std_bps(&prior_vec) > max_vol
        {
            return Ok(build_flat(
                0,
                0,
                CarryV2ExitReason::PriorVolatilityTooHigh,
                "prior_vol_high",
            ));
        }

        if forecast_10h_bps.abs() < self.config.min_forecast_bps {
            return Ok(build_flat(0, 0, CarryV2ExitReason::NoSignal, "no_signal"));
        }
        let sign = if forecast_10h_bps > Decimal::ZERO {
            -1
        } else {
            1
        };

        // N-period persistence gate: last N causal slots must share sign and beat cost buffer.
        let need_n = self.config.persistence_min_consecutive_slots;
        let total_exit_cost_bps = self.config.leg_exit_fee_bps[0]
            + self.config.leg_exit_fee_bps[1]
            + self.config.stressed_exit_spread_bps;
        let min_slot_mag_bps = if slots_per_10h > 0 {
            (self.config.persistence_edge_cost_mult * total_exit_cost_bps)
                / Decimal::from(slots_per_10h)
        } else {
            Decimal::ZERO
        };
        let tail = &prior_vec[prior_vec.len() - need_n..];
        let confirmed = tail
            .iter()
            .rev()
            .take_while(|&&r| {
                let aligned = if sign < 0 { r * BPS } else { -r * BPS };
                aligned > Decimal::ZERO
                    && aligned
                        >= min_slot_mag_bps
                            .min(self.config.min_forecast_bps / Decimal::from(slots_per_10h))
            })
            .count();
        if confirmed < need_n {
            return Ok(build_flat(
                sign,
                confirmed,
                CarryV2ExitReason::FailedPersistenceGate,
                "failed_persistence",
            ));
        }

        let mut prev_ms = 0_u64;
        let mut entry_idx = None;
        for (idx, f) in self.frames.iter().enumerate() {
            ensure!(
                f.at_ms > prev_ms && f.leg0_price > Decimal::ZERO && f.leg1_price > Decimal::ZERO,
                "carry V2 frames must strictly increase with positive prices"
            );
            prev_ms = f.at_ms;
            if entry_idx.is_none()
                && (self.config.decision_start_ms..self.config.end_ms).contains(&f.at_ms)
            {
                entry_idx = Some(idx);
            }
        }
        let start_idx = entry_idx.ok_or_else(|| anyhow::anyhow!("no entry frame in campaign"))?;
        let entry = &self.frames[start_idx];
        let required_dist = self.config.partner_fee_bps
            + self.config.conditional_markout_bps
            + self.config.min_entry_profit_bps;
        if entry.observed_entry_quote_distance_bps < required_dist {
            return Ok(build_flat(
                sign,
                confirmed,
                CarryV2ExitReason::BlockedEntryDistance,
                "blocked_entry_distance",
            ));
        }
        if self.config.is_rwa
            && is_in_rwa_pre_close_flatten_window(
                entry.at_ms,
                self.config.rwa_flatten_lead_ms,
                DEFAULT_MULTI_DAY_GAP_MS,
            )
        {
            return Ok(build_flat(
                sign,
                confirmed,
                CarryV2ExitReason::RwaPreCloseFlatten,
                "blocked_rwa_close_window",
            ));
        }
        if self.config.settle_no_entry_window_ms > 0 {
            let w = self.config.settle_no_entry_window_ms;
            for leg in 0..2 {
                let iv = self.config.funding_intervals_ms[leg];
                let off = self.config.funding_offsets_ms[leg];
                let k = slot_index(entry.at_ms, iv, off);
                let prev_slot_ms = (k.saturating_mul(u128::from(iv)) + u128::from(off))
                    .saturating_sub(u128::from(iv)) as u64;
                let next_slot_ms = (k * u128::from(iv) + u128::from(off)) as u64;
                if entry.at_ms.saturating_sub(prev_slot_ms) <= w
                    || next_slot_ms.saturating_sub(entry.at_ms) <= w
                {
                    return Ok(build_flat(
                        sign,
                        confirmed,
                        CarryV2ExitReason::BlockedEntrySettlementWindow,
                        "blocked_settlement_window",
                    ));
                }
            }
        }

        let entry_fx = entry.leg_fx_to_usd.unwrap_or([Decimal::ONE, Decimal::ONE]);
        let entry_px = [entry.leg0_price, entry.leg1_price];
        let avg_px_usd = (entry_px[0] * entry_fx[0] + entry_px[1] * entry_fx[1]) / Decimal::from(2);
        let base_qty = self.config.target_leg_notional_usd / avg_px_usd;
        let q_init = [
            base_qty * Decimal::from(sign),
            -base_qty * Decimal::from(sign),
        ];
        let leg_cap = self.config.resolved_leg_capitals();
        let mut leg_fees = [
            entry_px[0] * entry_fx[0] * base_qty * self.config.leg_entry_fee_bps[0] / BPS,
            entry_px[1] * entry_fx[1] * base_qty * self.config.leg_entry_fee_bps[1] / BPS,
        ];
        let mut leg_funding = [Decimal::ZERO; 2];
        let mut leg_realized = [Decimal::ZERO; 2];
        let mut leg_spread = [Decimal::ZERO; 2];
        let mut open_frac = Decimal::ONE;
        let mut deleveraging_events = 0usize;
        let mut min_liq_buffer = Decimal::ONE;
        let mut exit_reason = CarryV2ExitReason::CampaignEnd;
        let mut expected_leg_slots = [0usize; 2];
        let mut witnessed_leg_slots = [0usize; 2];
        let mut missing_leg_slots = [0usize; 2];
        let mut prev_slots = [
            slot_index(
                entry.at_ms,
                self.config.funding_intervals_ms[0],
                self.config.funding_offsets_ms[0],
            ),
            slot_index(
                entry.at_ms,
                self.config.funding_intervals_ms[1],
                self.config.funding_offsets_ms[1],
            ),
        ];
        let mut peak_equity = self.config.capital_usd;
        let mut max_drawdown_usd = (leg_fees[0] + leg_fees[1]).max(Decimal::ZERO);
        let mut mae_usd = Decimal::ZERO;
        let mut mfe_usd = Decimal::ZERO;
        let mut checkpoints = Vec::new();
        let entry_basis_bps = (entry.leg0_price - entry.leg1_price) / entry.leg1_price * BPS;

        for frame in &self.frames[start_idx + 1..] {
            if frame.at_ms > self.config.end_ms {
                break;
            }
            let px = [frame.leg0_price, frame.leg1_price];
            let fx = frame.leg_fx_to_usd.unwrap_or([Decimal::ONE, Decimal::ONE]);

            // 1. Asynchronous per-leg funding settlement.
            let mut slot_carry_bps_total = Decimal::ZERO;
            let mut any_leg_settled = false;
            for leg in 0..2 {
                let iv = self.config.funding_intervals_ms[leg];
                let off = self.config.funding_offsets_ms[leg];
                let cur_slot = slot_index(frame.at_ms, iv, off);
                let due_here = frame.at_ms % iv == off;
                ensure!(
                    frame.witnessed_leg_rates[leg].is_none() || due_here,
                    "leg {leg} funding witness does not match UTC schedule"
                );
                if open_frac > Decimal::ZERO {
                    let elapsed = usize::try_from(cur_slot - prev_slots[leg])?;
                    expected_leg_slots[leg] += elapsed;
                    if let Some(rate) = frame.witnessed_leg_rates[leg] {
                        witnessed_leg_slots[leg] += 1;
                        let q_open = q_init[leg] * open_frac;
                        leg_funding[leg] -= q_open * rate * px[leg] * fx[leg];
                        slot_carry_bps_total += if leg == 0 {
                            -Decimal::from(sign) * rate * BPS
                        } else {
                            Decimal::from(sign) * rate * BPS
                        };
                        any_leg_settled = true;
                        missing_leg_slots[leg] += elapsed.saturating_sub(1);
                    } else {
                        missing_leg_slots[leg] += elapsed;
                    }
                }
                prev_slots[leg] = cur_slot;
            }

            let mut reduce_frac = Decimal::ZERO;
            let mut next_reason = exit_reason;
            if open_frac > Decimal::ZERO {
                if self.config.exit_on_missing_witness
                    && (missing_leg_slots[0] + missing_leg_slots[1]) > 0
                {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::MissingFundingWitness;
                } else if any_leg_settled
                    && slot_carry_bps_total < self.config.trailing_exit_threshold_bps
                {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::TrailingFundingDecay;
                }
            }

            // 2. Per-leg isolated margin & synchronized dual-leg deleveraging (`L2`).
            if open_frac > Decimal::ZERO && reduce_frac == Decimal::ZERO {
                let mut bufs = [Decimal::ONE; 2];
                for leg in 0..2 {
                    let q_open = q_init[leg] * open_frac;
                    let upnl = q_open * (px[leg] - entry_px[leg]) * fx[leg];
                    let eq = leg_cap[leg] + leg_realized[leg] + upnl + leg_funding[leg]
                        - leg_fees[leg]
                        - leg_spread[leg];
                    let mm = q_open.abs() * px[leg] * fx[leg] * self.config.leg_mmr[leg];
                    bufs[leg] = if eq > Decimal::ZERO {
                        (eq - mm) / eq
                    } else {
                        Decimal::ZERO
                    };
                    min_liq_buffer = min_liq_buffer.min(bufs[leg]);
                }
                if bufs[0] < CARRY_V2_LIQ_BUFFER_TRIGGER || bufs[1] < CARRY_V2_LIQ_BUFFER_TRIGGER {
                    // Binary search smallest `delta_frac in (0, open_frac]` restoring both legs >= 25%.
                    let mut lo = Decimal::ZERO;
                    let mut hi = open_frac;
                    if !post_reduction_ok(
                        leg_cap,
                        leg_realized,
                        leg_funding,
                        leg_fees,
                        leg_spread,
                        entry_px,
                        px,
                        fx,
                        q_init,
                        open_frac,
                        hi,
                        self.config.leg_mmr,
                        self.config.leg_exit_fee_bps,
                        self.config.stressed_exit_spread_bps,
                    ) {
                        reduce_frac = open_frac;
                        next_reason = CarryV2ExitReason::MarginDeleveragedToFlat;
                    } else {
                        for _ in 0..32 {
                            let mid = (lo + hi) / Decimal::from(2);
                            if post_reduction_ok(
                                leg_cap,
                                leg_realized,
                                leg_funding,
                                leg_fees,
                                leg_spread,
                                entry_px,
                                px,
                                fx,
                                q_init,
                                open_frac,
                                mid,
                                self.config.leg_mmr,
                                self.config.leg_exit_fee_bps,
                                self.config.stressed_exit_spread_bps,
                            ) {
                                hi = mid;
                            } else {
                                lo = mid;
                            }
                        }
                        reduce_frac = hi;
                        deleveraging_events += 1;
                        if reduce_frac >= open_frac {
                            next_reason = CarryV2ExitReason::MarginDeleveragedToFlat;
                        }
                    }
                }
            }

            if reduce_frac > Decimal::ZERO {
                apply_slice_reduction(
                    reduce_frac,
                    q_init,
                    px,
                    entry_px,
                    fx,
                    self.config.leg_exit_fee_bps,
                    self.config.stressed_exit_spread_bps,
                    &mut leg_realized,
                    &mut leg_fees,
                    &mut leg_spread,
                );
                open_frac = (open_frac - reduce_frac).max(Decimal::ZERO);
                if open_frac == Decimal::ZERO {
                    exit_reason = next_reason;
                }
                reduce_frac = Decimal::ZERO;
            }

            // 3. Portfolio drawdown / RWA closure / basis / end-of-campaign full exit checks.
            if open_frac > Decimal::ZERO {
                let est_upnl = q_init[0] * open_frac * (px[0] - entry_px[0]) * fx[0]
                    + q_init[1] * open_frac * (px[1] - entry_px[1]) * fx[1];
                let est_eq = self.config.capital_usd
                    + (leg_realized[0] + leg_realized[1])
                    + est_upnl
                    + (leg_funding[0] + leg_funding[1])
                    - (leg_fees[0] + leg_fees[1])
                    - (leg_spread[0] + leg_spread[1]);
                let dd_now = (peak_equity - est_eq).max(Decimal::ZERO);
                let basis_bps = (px[0] - px[1]) / px[1] * BPS;
                let adv_basis = if sign < 0 {
                    basis_bps - entry_basis_bps
                } else {
                    entry_basis_bps - basis_bps
                };
                if self.config.is_rwa
                    && is_in_rwa_pre_close_flatten_window(
                        frame.at_ms,
                        self.config.rwa_flatten_lead_ms,
                        DEFAULT_MULTI_DAY_GAP_MS,
                    )
                {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::RwaPreCloseFlatten;
                } else if dd_now >= self.config.max_loss_budget_usd {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::LossBudgetBreached;
                } else if adv_basis >= self.config.max_basis_drawdown_bps {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::BasisDrawdownBreached;
                } else if frame.at_ms == self.config.end_ms {
                    reduce_frac = open_frac;
                    next_reason = CarryV2ExitReason::CampaignEnd;
                }
            }

            if reduce_frac > Decimal::ZERO {
                apply_slice_reduction(
                    reduce_frac,
                    q_init,
                    px,
                    entry_px,
                    fx,
                    self.config.leg_exit_fee_bps,
                    self.config.stressed_exit_spread_bps,
                    &mut leg_realized,
                    &mut leg_fees,
                    &mut leg_spread,
                );
                open_frac = (open_frac - reduce_frac).max(Decimal::ZERO);
                if open_frac == Decimal::ZERO {
                    exit_reason = next_reason;
                }
            }

            let cur_upnl = q_init[0] * open_frac * (px[0] - entry_px[0]) * fx[0]
                + q_init[1] * open_frac * (px[1] - entry_px[1]) * fx[1];
            let cur_price_pnl = (leg_realized[0] + leg_realized[1]) + cur_upnl;
            let cur_funding = leg_funding[0] + leg_funding[1];
            let cur_fees = leg_fees[0] + leg_fees[1];
            let cur_spread = leg_spread[0] + leg_spread[1];
            let marked_equity =
                self.config.capital_usd + cur_price_pnl + cur_funding - cur_fees - cur_spread;
            peak_equity = peak_equity.max(marked_equity);
            max_drawdown_usd = max_drawdown_usd.max(peak_equity - marked_equity);
            let pnl_from_entry = marked_equity - self.config.capital_usd;
            mae_usd = mae_usd.min(pnl_from_entry);
            mfe_usd = mfe_usd.max(pnl_from_entry);

            let elapsed = frame.at_ms - self.config.decision_start_ms;
            if elapsed.is_multiple_of(UNIT_MS) {
                checkpoints.push(TenHourCarryCheckpoint {
                    unit_index: usize::try_from(elapsed / UNIT_MS)?,
                    at_ms: frame.at_ms,
                    mark_equity_usd: marked_equity,
                    cumulative_funding_usd: cur_funding,
                    cumulative_fees_usd: cur_fees + cur_spread,
                    cumulative_price_pnl_usd: cur_price_pnl,
                    open: open_frac > Decimal::ZERO,
                });
            }
        }
        ensure!(
            open_frac == Decimal::ZERO,
            "carry V2 position remained open past campaign end"
        );

        let realized_pnl = leg_realized[0] + leg_realized[1];
        let funding_cash = leg_funding[0] + leg_funding[1];
        let fees_usd = leg_fees[0] + leg_fees[1];
        let exit_spread_cost_usd = leg_spread[0] + leg_spread[1];
        let terminal_equity_usd =
            self.config.capital_usd + realized_pnl + funding_cash - fees_usd - exit_spread_cost_usd;
        let net_variable_pnl_usd = terminal_equity_usd - self.config.capital_usd;
        let net_all_in_pnl_usd = net_variable_pnl_usd - fixed_infra_usd;
        let end_trade_drawdown_usd = (peak_equity - terminal_equity_usd).max(Decimal::ZERO);
        let witness_complete = missing_leg_slots[0] == 0 && missing_leg_slots[1] == 0;
        let status = if witness_complete {
            "settled_witnessed"
        } else {
            "incomplete_missing_witness"
        };

        let mut rep = MultiDayCarryV2Report {
            subtrack: "multiday_funding_carry_v2",
            market: self.config.market.clone(),
            legs: self.config.legs.clone(),
            status,
            frozen_leg0_sign: sign,
            median_prior_rate_diff_bps: median_diff_bps,
            pre_window_ten_hour_forecast_bps: forecast_10h_bps,
            persistence_slots_confirmed: confirmed,
            entered: true,
            exit_reason,
            effective_leg_notional_usd: self.config.target_leg_notional_usd,
            base_quantity: base_qty,
            terminal_open_fraction: open_frac,
            deleveraging_events,
            min_leg_liq_buffer_observed: min_liq_buffer,
            capital_usd: self.config.capital_usd,
            price_pnl_usd: realized_pnl,
            witnessed_funding_cash_usd: funding_cash,
            fees_usd,
            exit_spread_cost_usd,
            terminal_equity_usd,
            net_variable_pnl_usd,
            fixed_infra_usd,
            net_all_in_pnl_usd,
            max_drawdown_usd,
            mae_usd,
            mfe_usd,
            end_trade_drawdown_usd,
            expected_leg_slots,
            witnessed_leg_slots,
            missing_leg_slots,
            funding_witness_complete: witness_complete,
            cash_identity_reconciled: false,
            ten_hour_checkpoints: checkpoints,
        };
        rep.cash_identity_reconciled = Self::cash_components_reconcile(&rep);
        Ok(rep)
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn apply_slice_reduction(
    reduce_frac: Decimal,
    q_init: [Decimal; 2],
    px: [Decimal; 2],
    entry_px: [Decimal; 2],
    fx: [Decimal; 2],
    exit_fee_bps: [Decimal; 2],
    spread_bps: Decimal,
    leg_realized: &mut [Decimal; 2],
    leg_fees: &mut [Decimal; 2],
    leg_spread: &mut [Decimal; 2],
) {
    for leg in 0..2 {
        let q_slice = q_init[leg] * reduce_frac;
        leg_realized[leg] += q_slice * (px[leg] - entry_px[leg]) * fx[leg];
        leg_fees[leg] += q_slice.abs() * px[leg] * fx[leg] * exit_fee_bps[leg] / BPS;
        leg_spread[leg] +=
            q_slice.abs() * px[leg] * fx[leg] * (spread_bps / Decimal::from(2)) / BPS;
    }
}

#[cfg(test)]
#[path = "multiday_carry_v2_tests.rs"]
mod tests;
