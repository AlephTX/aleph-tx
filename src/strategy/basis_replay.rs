//! Venue-agnostic cross-venue basis continuous replay & ADL/Oracle stress evaluator (`S2 / S3`).
//!
//! Contains ZERO dependencies on `crate::exchanges::*`: drives [`BasisCoreEngine`] across
//! normalized two-leg [`BasisReplayFrame`] streams (including direct conversion from compiled
//! [`PerpFrame`] tapes) under `#694` continuous-coverage accounting, marketable-touch IOC
//! simulation, and deterministic ADL surviving-leg reduction checks.

use crate::daily_loss::DailyLossGuard;
use crate::order_budget::{OrderBudgetConfig, OrderIntentClass, VenueOrderBudget};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    FundingClockSample, NormalizedLegBook, ResidualRecoveryPolicy, quantize_shared_step_qty,
    quantize_step_qty,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pipeline_driver::{
    DEFAULT_MAX_CONTINUOUS_EVAL_GAP_MS, FULL_10H_CONTINUOUS_MS, ReplayWindowSpec,
};
use crate::strategy::pipeline_tape::load_perp_frames_from_path;
use crate::strategy::relative_value::Frame as PerpFrame;
use crate::strategy::tail_risk::{AdlDeltaBreakerConfig, PairedLeg};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

fn sim_utc_day(now_ms: u64) -> i32 {
    let days_since_unix = (now_ms / 86_400_000).min(i32::MAX as u64 - 719_163) as i32;
    719_163 + days_since_unix
}

fn decimal_from_f64(value: f64) -> Option<Decimal> {
    if !value.is_finite() {
        return None;
    }
    Decimal::from_f64_retain(value)
}

/// Synthetic or replayed forced exchange Auto-Deleveraging position shrinkage on one leg.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AdlShockEvent {
    pub leg: PairedLeg,
    /// Fraction of open position forcibly closed (`(0, 1]`).
    pub cut_fraction: f64,
}

/// One chronological two-leg snapshot for [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq)]
pub struct BasisReplayFrame {
    pub now_ms: u64,
    pub primary: NormalizedLegBook,
    pub hedge: NormalizedLegBook,
    pub reference_oracle_px: Option<Decimal>,
    pub regime: SessionRegime,
    pub primary_lease_ok: bool,
    pub adl_shock: Option<AdlShockEvent>,
    pub funding_clock: Option<FundingClockSample>,
    pub hedge_rtt_ms: Option<f64>,
    pub realized_vol_bps_per_sqrt_s: Option<f64>,
}

fn default_tape_session_regime() -> SessionRegime {
    SessionRegime::OffHours
}

/// Venue execution latency, cancel-cooldown, and sliding-window order-rate configuration
/// for [`run_continuous_basis_replay`]. Defaults preserve legacy zero-delay/unlimited replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayExecutionLatencyConfig {
    /// Execution arrival delay on primary-leg IOC/taker orders (`ms`, default `0`).
    pub primary_order_delay_ms: u64,
    /// Execution arrival delay on hedge-leg IOC/taker orders (`ms`, default `0`).
    pub hedge_order_delay_ms: u64,
    /// Minimum cancel/re-quote cooldown between consecutive entry dispatches (`ms`, default `0`).
    pub cancel_delay_ms: u64,
    /// Optional sliding-window order budget applied to both legs (exits/hedges remain exempt).
    pub order_budget: Option<OrderBudgetConfig>,
}

impl ReplayExecutionLatencyConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(budget) = &self.order_budget {
            budget.validate()?;
        }
        Ok(())
    }
}

/// Configuration for [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasisReplayConfig {
    pub core: BasisCoreConfig,
    pub constraints: BasisLegConstraints,
    pub window: ReplayWindowSpec,
    pub initial_capital_usd: f64,
    pub daily_loss_limit_pct: f64,
    pub primary_taker_fee_bps: f64,
    pub hedge_taker_fee_bps: f64,
    #[serde(default = "default_tape_session_regime")]
    pub tape_session_regime: SessionRegime,
    #[serde(default)]
    pub execution_latency: ReplayExecutionLatencyConfig,
}

impl BasisReplayConfig {
    pub fn validate(&self) -> Result<()> {
        self.core.validate()?;
        self.constraints.validate()?;
        self.window.validate()?;
        self.execution_latency.validate()?;
        ensure!(
            self.initial_capital_usd.is_finite() && self.initial_capital_usd > 0.0,
            "initial_capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be finite and in (0, 1)"
        );
        ensure!(
            self.primary_taker_fee_bps.is_finite()
                && self.hedge_taker_fee_bps.is_finite()
                && self.primary_taker_fee_bps >= 0.0
                && self.hedge_taker_fee_bps >= 0.0,
            "taker fees must be finite and >= 0"
        );
        Ok(())
    }
}

/// Full report emitted by [`run_continuous_basis_replay`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisReplayReport {
    pub eval_duration_ms: u64,
    pub observed_eval_span_ms: u64,
    pub max_eval_gap_ms: u64,
    pub is_full_10h_continuous: bool,
    pub warmup_ticks: u64,
    pub eval_ticks: u64,
    pub drain_ticks: u64,
    pub entries_filled: u64,
    pub exits_filled: u64,
    pub primary_adl_reduce_only_fills: u64,
    pub hedge_residual_fills: u64,
    pub non_reduce_only_residual_orders: u64,
    pub adl_halt_count: u64,
    pub oracle_blocked_ticks: u64,
    pub max_unplanned_residual_ms: u64,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_cash_usd: f64,
    pub peak_gross_notional_usd: f64,
    pub terminal_inv_primary: f64,
    pub terminal_inv_hedge: f64,
    pub daily_loss_risk_scale_end: f64,
    #[serde(default)]
    pub traded_notional_usd: f64,
    #[serde(default)]
    pub net_per_roundtrip_usd: Option<f64>,
    #[serde(default)]
    pub net_to_fee_ratio: Option<f64>,
    #[serde(default)]
    pub net_per_notional_bps: Option<f64>,
    #[serde(default)]
    pub rate_limit_blocked_entries: u64,
    #[serde(default)]
    pub latency_blocked_entries: u64,
    #[serde(default)]
    pub delayed_order_misses: u64,
}

struct ReplayCashLedger {
    cash_usd: f64,
    realized_pnl_usd: f64,
    fees_usd: f64,
    traded_notional_usd: f64,
}

struct LegTouchFill {
    is_buy: bool,
    qty: Decimal,
    exec_px: Decimal,
    fee_bps: f64,
    count_traded_notional: bool,
}

fn fill_leg_at_touch(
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

fn reducible_qty(inv: Decimal, is_buy: bool) -> Decimal {
    if (is_buy && inv < Decimal::ZERO) || (!is_buy && inv > Decimal::ZERO) {
        inv.abs()
    } else {
        Decimal::ZERO
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingLegExecution {
    leg: PairedLeg,
    exec_at_ms: u64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    is_entry: bool,
    is_exit: bool,
    is_primary_adl_ro: bool,
    is_hedge_residual: bool,
}

#[allow(clippy::too_many_arguments)]
fn execute_single_leg_at_book(
    book: &NormalizedLegBook,
    step_size: Decimal,
    fee_bps: f64,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    leg_pos: &mut Decimal,
    leg_cost_basis: &mut Decimal,
    ledger: &mut ReplayCashLedger,
) -> Result<bool> {
    let exec_px = if is_buy { book.ask_px } else { book.bid_px };
    let marketable = if is_buy {
        limit_price >= exec_px
    } else {
        limit_price <= exec_px
    };
    let vis = book.visible_size_within_limit(is_buy, limit_price);
    let exec_qty = if marketable {
        let cap = if reduce_only {
            qty.min(vis).min(reducible_qty(*leg_pos, is_buy))
        } else {
            qty.min(vis)
        };
        quantize_step_qty(cap, step_size).unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    if exec_qty > Decimal::ZERO
        && let Some(exec_vwap) = book.vwap_within_limit(is_buy, limit_price, exec_qty)
    {
        fill_leg_at_touch(
            leg_pos,
            leg_cost_basis,
            ledger,
            LegTouchFill {
                is_buy,
                qty: exec_qty,
                exec_px: exec_vwap,
                fee_bps,
                count_traded_notional: true,
            },
        )?;
        return Ok(true);
    }
    Ok(false)
}

fn admit_replay_entry_budget(
    primary_budget: Option<&mut VenueOrderBudget>,
    hedge_budget: Option<&mut VenueOrderBudget>,
    now_ms: u64,
) -> bool {
    let p_ok = primary_budget
        .map(|b| {
            b.admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_allowed()
        })
        .unwrap_or(true);
    let h_ok = hedge_budget
        .map(|b| {
            b.admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_allowed()
        })
        .unwrap_or(true);
    p_ok && h_ok
}

fn record_replay_leg_dispatch(budget: Option<&mut VenueOrderBudget>, now_ms: u64) {
    if let Some(b) = budget {
        b.record_dispatch(now_ms, 1);
    }
}

/// Run a continuous cross-venue basis replay across `warmup -> eval -> drain` without
/// resetting inventory, equity, or `DailyLossGuard`.
pub fn run_continuous_basis_replay(
    cfg: &BasisReplayConfig,
    frames: &[BasisReplayFrame],
) -> Result<BasisReplayReport> {
    cfg.validate()?;
    ensure!(!frames.is_empty(), "basis replay frames must not be empty");

    let mut engine = BasisCoreEngine::new(cfg.core.clone(), cfg.constraints)?;
    let mut daily_loss = DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        cfg.initial_capital_usd,
        sim_utc_day(cfg.window.warmup_start_ms),
    )?;

    let mut primary_budget = cfg
        .execution_latency
        .order_budget
        .map(VenueOrderBudget::new)
        .transpose()?;
    let mut hedge_budget = cfg
        .execution_latency
        .order_budget
        .map(VenueOrderBudget::new)
        .transpose()?;
    let mut pending_legs: Vec<PendingLegExecution> = Vec::new();
    let mut last_cancel_or_order_ms: Option<u64> = None;

    let dust = cfg
        .constraints
        .primary_step_size
        .min(cfg.constraints.hedge_step_size)
        * Decimal::new(5, 1);

    let mut inv_primary = Decimal::ZERO;
    let mut inv_hedge = Decimal::ZERO;
    let mut primary_cost = Decimal::ZERO;
    let mut hedge_cost = Decimal::ZERO;
    let mut ledger = ReplayCashLedger {
        cash_usd: cfg.initial_capital_usd,
        realized_pnl_usd: 0.0_f64,
        fees_usd: 0.0_f64,
        traded_notional_usd: 0.0_f64,
    };

    let mut prev_ms = 0_u64;
    let mut first_eval_ms: Option<u64> = None;
    let mut last_eval_ms: Option<u64> = None;
    let mut prev_eval_ms: Option<u64> = None;
    let mut max_eval_gap_ms = 0_u64;

    let mut warmup_ticks = 0_u64;
    let mut eval_ticks = 0_u64;
    let mut drain_ticks = 0_u64;
    let mut entries_filled = 0_u64;
    let mut exits_filled = 0_u64;
    let mut primary_adl_reduce_only_fills = 0_u64;
    let mut hedge_residual_fills = 0_u64;
    let mut non_reduce_only_residual_orders = 0_u64;
    let mut adl_halt_count = 0_u64;
    let mut oracle_blocked_ticks = 0_u64;
    let mut rate_limit_blocked_entries = 0_u64;
    let mut latency_blocked_entries = 0_u64;
    let mut delayed_order_misses = 0_u64;
    let mut residual_since_ms: Option<u64> = None;
    let mut max_unplanned_residual_ms = 0_u64;
    let mut peak_gross_notional_usd = 0.0_f64;

    for (idx, frame) in frames.iter().enumerate() {
        let now_ms = frame.now_ms;
        ensure!(now_ms > 0, "frame {idx}: now_ms must be > 0");
        ensure!(
            now_ms >= cfg.window.warmup_start_ms && now_ms <= cfg.window.drain_end_ms,
            "frame {idx}: timestamp {now_ms} outside [warmup_start_ms, drain_end_ms]"
        );
        if prev_ms > 0 {
            ensure!(
                now_ms > prev_ms,
                "frame {idx}: non-increasing timestamp {now_ms} <= {prev_ms}"
            );
        }
        prev_ms = now_ms;

        let in_warmup = now_ms < cfg.window.eval_start_ms;
        let in_drain = now_ms > cfg.window.eval_end_ms;
        if in_warmup {
            warmup_ticks += 1;
        } else if in_drain {
            drain_ticks += 1;
        } else {
            eval_ticks += 1;
            if first_eval_ms.is_none() {
                first_eval_ms = Some(now_ms);
            }
            if let Some(prev_eval) = prev_eval_ms {
                max_eval_gap_ms = max_eval_gap_ms.max(now_ms.saturating_sub(prev_eval));
            }
            prev_eval_ms = Some(now_ms);
            last_eval_ms = Some(now_ms);
        }

        ensure!(
            frame.primary.bid_px > Decimal::ZERO
                && frame.primary.ask_px > frame.primary.bid_px
                && frame.hedge.bid_px > Decimal::ZERO
                && frame.hedge.ask_px > frame.hedge.bid_px,
            "frame {idx}: primary and hedge books must have positive non-crossed top prices"
        );

        let pm = ((frame.primary.bid_px + frame.primary.ask_px) * Decimal::new(5, 1))
            .to_f64()
            .context("primary mid overflow")?;
        let hm = ((frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1))
            .to_f64()
            .context("hedge mid overflow")?;

        if let Some(shock) = frame.adl_shock {
            ensure!(
                shock.cut_fraction.is_finite()
                    && shock.cut_fraction > 0.0
                    && shock.cut_fraction <= 1.0,
                "frame {idx}: ADL cut_fraction must be in (0, 1]"
            );
            let frac_dec =
                decimal_from_f64(shock.cut_fraction).context("non-finite ADL cut_fraction")?;
            match shock.leg {
                PairedLeg::Primary if inv_primary.abs() > dust => {
                    let cut_qty = quantize_step_qty(
                        inv_primary.abs() * frac_dec,
                        cfg.constraints.primary_step_size,
                    )?;
                    let bounded_cut = cut_qty.min(inv_primary.abs());
                    if bounded_cut > Decimal::ZERO {
                        let buy_to_cut = inv_primary < Decimal::ZERO;
                        let mid_dec =
                            (frame.primary.bid_px + frame.primary.ask_px) * Decimal::new(5, 1);
                        fill_leg_at_touch(
                            &mut inv_primary,
                            &mut primary_cost,
                            &mut ledger,
                            LegTouchFill {
                                is_buy: buy_to_cut,
                                qty: bounded_cut,
                                exec_px: mid_dec,
                                fee_bps: 0.0,
                                count_traded_notional: false,
                            },
                        )?;
                    }
                }
                PairedLeg::Hedge if inv_hedge.abs() > dust => {
                    let cut_qty = quantize_step_qty(
                        inv_hedge.abs() * frac_dec,
                        cfg.constraints.hedge_step_size,
                    )?;
                    let bounded_cut = cut_qty.min(inv_hedge.abs());
                    if bounded_cut > Decimal::ZERO {
                        let buy_to_cut = inv_hedge < Decimal::ZERO;
                        let mid_dec =
                            (frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1);
                        fill_leg_at_touch(
                            &mut inv_hedge,
                            &mut hedge_cost,
                            &mut ledger,
                            LegTouchFill {
                                is_buy: buy_to_cut,
                                qty: bounded_cut,
                                exec_px: mid_dec,
                                fee_bps: 0.0,
                                count_traded_notional: false,
                            },
                        )?;
                    }
                }
                _ => {}
            }
            engine.reconcile_positions(
                inv_primary,
                inv_hedge,
                frame.primary.receipt_ms,
                frame.hedge.receipt_ms,
                now_ms,
            );
        }

        if !pending_legs.is_empty() {
            let mut still_pending = Vec::with_capacity(pending_legs.len());
            let mut settled_any = false;
            let mut due_entry_filled = false;
            let mut due_exit_filled = false;
            for pend in pending_legs.drain(..) {
                if pend.exec_at_ms > now_ms {
                    still_pending.push(pend);
                    continue;
                }
                settled_any = true;
                let filled = match pend.leg {
                    PairedLeg::Primary => execute_single_leg_at_book(
                        &frame.primary,
                        cfg.constraints.primary_step_size,
                        cfg.primary_taker_fee_bps,
                        pend.is_buy,
                        pend.qty,
                        pend.limit_price,
                        pend.reduce_only,
                        &mut inv_primary,
                        &mut primary_cost,
                        &mut ledger,
                    )?,
                    PairedLeg::Hedge => execute_single_leg_at_book(
                        &frame.hedge,
                        cfg.constraints.hedge_step_size,
                        cfg.hedge_taker_fee_bps,
                        pend.is_buy,
                        pend.qty,
                        pend.limit_price,
                        pend.reduce_only,
                        &mut inv_hedge,
                        &mut hedge_cost,
                        &mut ledger,
                    )?,
                };
                if filled {
                    if pend.is_entry {
                        due_entry_filled = true;
                    }
                    if pend.is_exit {
                        due_exit_filled = true;
                    }
                    if pend.is_primary_adl_ro {
                        primary_adl_reduce_only_fills += 1;
                    }
                    if pend.is_hedge_residual {
                        hedge_residual_fills += 1;
                    }
                } else {
                    delayed_order_misses += 1;
                }
            }
            pending_legs = still_pending;
            if due_entry_filled {
                entries_filled += 1;
            }
            if due_exit_filled {
                exits_filled += 1;
            }
            if settled_any && pending_legs.is_empty() {
                last_cancel_or_order_ms = Some(now_ms);
                engine.reconcile_positions(
                    inv_primary,
                    inv_hedge,
                    frame.primary.receipt_ms,
                    frame.hedge.receipt_ms,
                    now_ms,
                );
            }
        }

        let gross_ntl = inv_primary.abs().to_f64().unwrap_or(0.0) * pm
            + inv_hedge.abs().to_f64().unwrap_or(0.0) * hm;
        peak_gross_notional_usd = peak_gross_notional_usd.max(gross_ntl);

        let mtm_unrealized_p = ((frame.primary.bid_px + frame.primary.ask_px) * Decimal::new(5, 1)
            - primary_cost)
            * inv_primary;
        let mtm_unrealized_h = ((frame.hedge.bid_px + frame.hedge.ask_px) * Decimal::new(5, 1)
            - hedge_cost)
            * inv_hedge;
        let eq_delta = ledger.realized_pnl_usd - ledger.fees_usd
            + mtm_unrealized_p.to_f64().unwrap_or(0.0)
            + mtm_unrealized_h.to_f64().unwrap_or(0.0);
        let equity_usd = cfg.initial_capital_usd + eq_delta;
        ensure!(
            equity_usd.is_finite(),
            "frame {idx}: equity became non-finite"
        );
        let _ = daily_loss.check(equity_usd, sim_utc_day(now_ms));

        let prev_oracle_blocks = engine.counters.oracle_blocked_entries;
        let action = engine.on_books_with_context(
            now_ms,
            &frame.primary,
            &frame.hedge,
            &daily_loss,
            frame.primary_lease_ok,
            frame.reference_oracle_px,
            frame.regime,
            BasisMarketContext {
                funding_clock: frame.funding_clock,
                reference_oracles: None,
                hedge_rtt_ms: frame.hedge_rtt_ms,
                realized_vol_bps_per_sqrt_s: frame.realized_vol_bps_per_sqrt_s,
            },
        );
        if engine.counters.oracle_blocked_entries > prev_oracle_blocks {
            oracle_blocked_ticks += 1;
        }

        match action {
            BasisCoreAction::Hold { .. } => {}
            BasisCoreAction::HaltAndFlatten { .. } => {
                adl_halt_count += 1;
            }
            BasisCoreAction::EmergencyReducePrimary {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => {
                if !reduce_only {
                    non_reduce_only_residual_orders += 1;
                }
                record_replay_leg_dispatch(primary_budget.as_mut(), now_ms);
                last_cancel_or_order_ms = Some(now_ms);
                let delay = cfg.execution_latency.primary_order_delay_ms;
                if delay == 0 {
                    if execute_single_leg_at_book(
                        &frame.primary,
                        cfg.constraints.primary_step_size,
                        cfg.primary_taker_fee_bps,
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        &mut inv_primary,
                        &mut primary_cost,
                        &mut ledger,
                    )? && reduce_only
                    {
                        primary_adl_reduce_only_fills += 1;
                    }
                    engine.reconcile_positions(
                        inv_primary,
                        inv_hedge,
                        frame.primary.receipt_ms,
                        frame.hedge.receipt_ms,
                        now_ms,
                    );
                } else {
                    pending_legs.push(PendingLegExecution {
                        leg: PairedLeg::Primary,
                        exec_at_ms: now_ms.saturating_add(delay),
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        is_entry: false,
                        is_exit: false,
                        is_primary_adl_ro: reduce_only,
                        is_hedge_residual: false,
                    });
                }
            }
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                reduce_only,
            } => {
                if !reduce_only {
                    non_reduce_only_residual_orders += 1;
                }
                record_replay_leg_dispatch(hedge_budget.as_mut(), now_ms);
                last_cancel_or_order_ms = Some(now_ms);
                let delay = cfg.execution_latency.hedge_order_delay_ms;
                if delay == 0 {
                    if execute_single_leg_at_book(
                        &frame.hedge,
                        cfg.constraints.hedge_step_size,
                        cfg.hedge_taker_fee_bps,
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        &mut inv_hedge,
                        &mut hedge_cost,
                        &mut ledger,
                    )? {
                        hedge_residual_fills += 1;
                    }
                    engine.reconcile_positions(
                        inv_primary,
                        inv_hedge,
                        frame.primary.receipt_ms,
                        frame.hedge.receipt_ms,
                        now_ms,
                    );
                } else {
                    pending_legs.push(PendingLegExecution {
                        leg: PairedLeg::Hedge,
                        exec_at_ms: now_ms.saturating_add(delay),
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        is_entry: false,
                        is_exit: false,
                        is_primary_adl_ro: false,
                        is_hedge_residual: true,
                    });
                }
            }
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                ..
            } => {
                record_replay_leg_dispatch(primary_budget.as_mut(), now_ms);
                record_replay_leg_dispatch(hedge_budget.as_mut(), now_ms);
                last_cancel_or_order_ms = Some(now_ms);
                let p_delay = cfg.execution_latency.primary_order_delay_ms;
                let h_delay = cfg.execution_latency.hedge_order_delay_ms;
                if p_delay == 0 && h_delay == 0 {
                    let p_exec = if direction_primary_buy {
                        frame.primary.ask_px
                    } else {
                        frame.primary.bid_px
                    };
                    let h_exec = if !direction_primary_buy {
                        frame.hedge.ask_px
                    } else {
                        frame.hedge.bid_px
                    };
                    let p_mkt = if direction_primary_buy {
                        primary_limit_px >= p_exec
                    } else {
                        primary_limit_px <= p_exec
                    };
                    let h_mkt = if !direction_primary_buy {
                        hedge_limit_px >= h_exec
                    } else {
                        hedge_limit_px <= h_exec
                    };
                    if p_mkt && h_mkt && qty > Decimal::ZERO {
                        let p_vis = frame
                            .primary
                            .visible_size_within_limit(direction_primary_buy, primary_limit_px);
                        let h_vis = frame
                            .hedge
                            .visible_size_within_limit(!direction_primary_buy, hedge_limit_px);
                        let raw_close = qty
                            .min(p_vis)
                            .min(h_vis)
                            .min(reducible_qty(inv_primary, direction_primary_buy))
                            .min(reducible_qty(inv_hedge, !direction_primary_buy));
                        let close_q = if raw_close > Decimal::ZERO {
                            quantize_shared_step_qty(
                                raw_close,
                                cfg.constraints.primary_step_size,
                                cfg.constraints.hedge_step_size,
                            )
                            .unwrap_or(Decimal::ZERO)
                        } else {
                            Decimal::ZERO
                        };
                        if close_q > Decimal::ZERO
                            && let (Some(p_vwap), Some(h_vwap)) = (
                                frame.primary.vwap_within_limit(
                                    direction_primary_buy,
                                    primary_limit_px,
                                    close_q,
                                ),
                                frame.hedge.vwap_within_limit(
                                    !direction_primary_buy,
                                    hedge_limit_px,
                                    close_q,
                                ),
                            )
                        {
                            fill_leg_at_touch(
                                &mut inv_primary,
                                &mut primary_cost,
                                &mut ledger,
                                LegTouchFill {
                                    is_buy: direction_primary_buy,
                                    qty: close_q,
                                    exec_px: p_vwap,
                                    fee_bps: cfg.primary_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            fill_leg_at_touch(
                                &mut inv_hedge,
                                &mut hedge_cost,
                                &mut ledger,
                                LegTouchFill {
                                    is_buy: !direction_primary_buy,
                                    qty: close_q,
                                    exec_px: h_vwap,
                                    fee_bps: cfg.hedge_taker_fee_bps,
                                    count_traded_notional: true,
                                },
                            )?;
                            exits_filled += 1;
                        }
                    }
                    engine.reconcile_positions(
                        inv_primary,
                        inv_hedge,
                        frame.primary.receipt_ms,
                        frame.hedge.receipt_ms,
                        now_ms,
                    );
                } else {
                    let close_cap = qty
                        .min(reducible_qty(inv_primary, direction_primary_buy))
                        .min(reducible_qty(inv_hedge, !direction_primary_buy));
                    let shared_q = if close_cap > Decimal::ZERO {
                        quantize_shared_step_qty(
                            close_cap,
                            cfg.constraints.primary_step_size,
                            cfg.constraints.hedge_step_size,
                        )
                        .unwrap_or(Decimal::ZERO)
                    } else {
                        Decimal::ZERO
                    };
                    if shared_q > Decimal::ZERO {
                        let mut imm_filled = false;
                        if p_delay == 0 {
                            if execute_single_leg_at_book(
                                &frame.primary,
                                cfg.constraints.primary_step_size,
                                cfg.primary_taker_fee_bps,
                                direction_primary_buy,
                                shared_q,
                                primary_limit_px,
                                true,
                                &mut inv_primary,
                                &mut primary_cost,
                                &mut ledger,
                            )? {
                                imm_filled = true;
                            } else {
                                delayed_order_misses += 1;
                            }
                        } else {
                            pending_legs.push(PendingLegExecution {
                                leg: PairedLeg::Primary,
                                exec_at_ms: now_ms.saturating_add(p_delay),
                                is_buy: direction_primary_buy,
                                qty: shared_q,
                                limit_price: primary_limit_px,
                                reduce_only: true,
                                is_entry: false,
                                is_exit: true,
                                is_primary_adl_ro: false,
                                is_hedge_residual: false,
                            });
                        }
                        if h_delay == 0 {
                            if execute_single_leg_at_book(
                                &frame.hedge,
                                cfg.constraints.hedge_step_size,
                                cfg.hedge_taker_fee_bps,
                                !direction_primary_buy,
                                shared_q,
                                hedge_limit_px,
                                true,
                                &mut inv_hedge,
                                &mut hedge_cost,
                                &mut ledger,
                            )? {
                                imm_filled = true;
                            } else {
                                delayed_order_misses += 1;
                            }
                        } else {
                            pending_legs.push(PendingLegExecution {
                                leg: PairedLeg::Hedge,
                                exec_at_ms: now_ms.saturating_add(h_delay),
                                is_buy: !direction_primary_buy,
                                qty: shared_q,
                                limit_price: hedge_limit_px,
                                reduce_only: true,
                                is_entry: false,
                                is_exit: !imm_filled,
                                is_primary_adl_ro: false,
                                is_hedge_residual: false,
                            });
                        }
                        if imm_filled {
                            exits_filled += 1;
                        }
                    }
                    if pending_legs.is_empty() {
                        engine.reconcile_positions(
                            inv_primary,
                            inv_hedge,
                            frame.primary.receipt_ms,
                            frame.hedge.receipt_ms,
                            now_ms,
                        );
                    }
                }
            }
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                ..
            } => {
                let cooldown_blocked = cfg.execution_latency.cancel_delay_ms > 0
                    && last_cancel_or_order_ms.is_some_and(|t| {
                        now_ms < t.saturating_add(cfg.execution_latency.cancel_delay_ms)
                    });
                let budget_allowed = admit_replay_entry_budget(
                    primary_budget.as_mut(),
                    hedge_budget.as_mut(),
                    now_ms,
                );
                if cooldown_blocked {
                    latency_blocked_entries += 1;
                    engine.reconcile_positions(
                        inv_primary,
                        inv_hedge,
                        frame.primary.receipt_ms,
                        frame.hedge.receipt_ms,
                        now_ms,
                    );
                } else if !budget_allowed {
                    rate_limit_blocked_entries += 1;
                    engine.reconcile_positions(
                        inv_primary,
                        inv_hedge,
                        frame.primary.receipt_ms,
                        frame.hedge.receipt_ms,
                        now_ms,
                    );
                } else {
                    let p_delay = cfg.execution_latency.primary_order_delay_ms;
                    let h_delay = cfg.execution_latency.hedge_order_delay_ms;
                    if !in_warmup && !in_drain && qty > Decimal::ZERO {
                        record_replay_leg_dispatch(primary_budget.as_mut(), now_ms);
                        record_replay_leg_dispatch(hedge_budget.as_mut(), now_ms);
                        last_cancel_or_order_ms = Some(now_ms);
                        if p_delay == 0 && h_delay == 0 {
                            let p_exec = if direction_primary_buy {
                                frame.primary.ask_px
                            } else {
                                frame.primary.bid_px
                            };
                            let h_exec = if !direction_primary_buy {
                                frame.hedge.ask_px
                            } else {
                                frame.hedge.bid_px
                            };
                            let p_mkt = if direction_primary_buy {
                                primary_limit_px >= p_exec
                            } else {
                                primary_limit_px <= p_exec
                            };
                            let h_mkt = if !direction_primary_buy {
                                hedge_limit_px >= h_exec
                            } else {
                                hedge_limit_px <= h_exec
                            };
                            if p_mkt && h_mkt {
                                let p_vis = frame.primary.visible_size_within_limit(
                                    direction_primary_buy,
                                    primary_limit_px,
                                );
                                let h_vis = frame.hedge.visible_size_within_limit(
                                    !direction_primary_buy,
                                    hedge_limit_px,
                                );
                                let raw_fill = qty.min(p_vis).min(h_vis);
                                let fill_q = if raw_fill > Decimal::ZERO {
                                    quantize_shared_step_qty(
                                        raw_fill,
                                        cfg.constraints.primary_step_size,
                                        cfg.constraints.hedge_step_size,
                                    )
                                    .unwrap_or(Decimal::ZERO)
                                } else {
                                    Decimal::ZERO
                                };
                                if fill_q > Decimal::ZERO
                                    && let (Some(p_vwap), Some(h_vwap)) = (
                                        frame.primary.vwap_within_limit(
                                            direction_primary_buy,
                                            primary_limit_px,
                                            fill_q,
                                        ),
                                        frame.hedge.vwap_within_limit(
                                            !direction_primary_buy,
                                            hedge_limit_px,
                                            fill_q,
                                        ),
                                    )
                                {
                                    fill_leg_at_touch(
                                        &mut inv_primary,
                                        &mut primary_cost,
                                        &mut ledger,
                                        LegTouchFill {
                                            is_buy: direction_primary_buy,
                                            qty: fill_q,
                                            exec_px: p_vwap,
                                            fee_bps: cfg.primary_taker_fee_bps,
                                            count_traded_notional: true,
                                        },
                                    )?;
                                    fill_leg_at_touch(
                                        &mut inv_hedge,
                                        &mut hedge_cost,
                                        &mut ledger,
                                        LegTouchFill {
                                            is_buy: !direction_primary_buy,
                                            qty: fill_q,
                                            exec_px: h_vwap,
                                            fee_bps: cfg.hedge_taker_fee_bps,
                                            count_traded_notional: true,
                                        },
                                    )?;
                                    entries_filled += 1;
                                }
                            }
                        } else {
                            let mut imm_filled = false;
                            if p_delay == 0 {
                                if execute_single_leg_at_book(
                                    &frame.primary,
                                    cfg.constraints.primary_step_size,
                                    cfg.primary_taker_fee_bps,
                                    direction_primary_buy,
                                    qty,
                                    primary_limit_px,
                                    false,
                                    &mut inv_primary,
                                    &mut primary_cost,
                                    &mut ledger,
                                )? {
                                    imm_filled = true;
                                } else {
                                    delayed_order_misses += 1;
                                }
                            } else {
                                pending_legs.push(PendingLegExecution {
                                    leg: PairedLeg::Primary,
                                    exec_at_ms: now_ms.saturating_add(p_delay),
                                    is_buy: direction_primary_buy,
                                    qty,
                                    limit_price: primary_limit_px,
                                    reduce_only: false,
                                    is_entry: true,
                                    is_exit: false,
                                    is_primary_adl_ro: false,
                                    is_hedge_residual: false,
                                });
                            }
                            if h_delay == 0 {
                                if execute_single_leg_at_book(
                                    &frame.hedge,
                                    cfg.constraints.hedge_step_size,
                                    cfg.hedge_taker_fee_bps,
                                    !direction_primary_buy,
                                    qty,
                                    hedge_limit_px,
                                    false,
                                    &mut inv_hedge,
                                    &mut hedge_cost,
                                    &mut ledger,
                                )? {
                                    imm_filled = true;
                                } else {
                                    delayed_order_misses += 1;
                                }
                            } else {
                                pending_legs.push(PendingLegExecution {
                                    leg: PairedLeg::Hedge,
                                    exec_at_ms: now_ms.saturating_add(h_delay),
                                    is_buy: !direction_primary_buy,
                                    qty,
                                    limit_price: hedge_limit_px,
                                    reduce_only: false,
                                    is_entry: !imm_filled,
                                    is_exit: false,
                                    is_primary_adl_ro: false,
                                    is_hedge_residual: false,
                                });
                            }
                            if imm_filled {
                                entries_filled += 1;
                            }
                        }
                    }
                    if pending_legs.is_empty() {
                        engine.reconcile_positions(
                            inv_primary,
                            inv_hedge,
                            frame.primary.receipt_ms,
                            frame.hedge.receipt_ms,
                            now_ms,
                        );
                    }
                }
            }
        }

        if (inv_primary + inv_hedge).abs() > dust {
            let start = *residual_since_ms.get_or_insert(now_ms);
            max_unplanned_residual_ms = max_unplanned_residual_ms.max(now_ms.saturating_sub(start));
        } else {
            residual_since_ms = None;
        }
    }

    let (observed_eval_span_ms, effective_max_eval_gap_ms) =
        if let (Some(first), Some(last)) = (first_eval_ms, last_eval_ms) {
            let lead_gap = first.saturating_sub(cfg.window.eval_start_ms);
            let tail_gap = cfg.window.eval_end_ms.saturating_sub(last);
            (
                last.saturating_sub(first),
                max_eval_gap_ms.max(lead_gap).max(tail_gap),
            )
        } else {
            (0, cfg.window.eval_duration_ms())
        };
    let is_full_10h_continuous = cfg.window.is_full_10h_continuous()
        && eval_ticks >= 2
        && observed_eval_span_ms >= FULL_10H_CONTINUOUS_MS
        && effective_max_eval_gap_ms <= DEFAULT_MAX_CONTINUOUS_EVAL_GAP_MS;

    let net_cash_usd = ledger.realized_pnl_usd - ledger.fees_usd;
    let net_per_roundtrip_usd = (exits_filled > 0).then(|| net_cash_usd / (exits_filled as f64));
    let net_to_fee_ratio = (ledger.fees_usd > 0.0).then(|| net_cash_usd / ledger.fees_usd);
    let net_per_notional_bps = (ledger.traded_notional_usd > 0.0)
        .then(|| (net_cash_usd / ledger.traded_notional_usd) * 10_000.0);

    Ok(BasisReplayReport {
        eval_duration_ms: cfg.window.eval_duration_ms(),
        observed_eval_span_ms,
        max_eval_gap_ms: effective_max_eval_gap_ms,
        is_full_10h_continuous,
        warmup_ticks,
        eval_ticks,
        drain_ticks,
        entries_filled,
        exits_filled,
        primary_adl_reduce_only_fills,
        hedge_residual_fills,
        non_reduce_only_residual_orders,
        adl_halt_count,
        oracle_blocked_ticks,
        max_unplanned_residual_ms,
        realized_pnl_usd: ledger.realized_pnl_usd,
        fees_usd: ledger.fees_usd,
        net_cash_usd,
        peak_gross_notional_usd,
        terminal_inv_primary: inv_primary.to_f64().unwrap_or(0.0),
        terminal_inv_hedge: inv_hedge.to_f64().unwrap_or(0.0),
        daily_loss_risk_scale_end: daily_loss.risk_scale(),
        traded_notional_usd: ledger.traded_notional_usd,
        net_per_roundtrip_usd,
        net_to_fee_ratio,
        net_per_notional_bps,
        rate_limit_blocked_entries,
        latency_blocked_entries,
        delayed_order_misses,
    })
}

fn perp_book_to_leg_book(
    now_ms: u64,
    book: &crate::strategy::relative_value::Book,
    base_per_contract: Decimal,
) -> Option<NormalizedLegBook> {
    if !book.tradable || book.timestamp_ms == 0 || book.timestamp_ms > now_ms {
        return None;
    }
    let mut bids = Vec::with_capacity(book.bids.len());
    for lvl in &book.bids {
        let sz = lvl.contracts * base_per_contract;
        if lvl.price > Decimal::ZERO && sz > Decimal::ZERO {
            bids.push((lvl.price, sz));
        }
    }
    let mut asks = Vec::with_capacity(book.asks.len());
    for lvl in &book.asks {
        let sz = lvl.contracts * base_per_contract;
        if lvl.price > Decimal::ZERO && sz > Decimal::ZERO {
            asks.push((lvl.price, sz));
        }
    }
    let (bid_px, bid_sz) = *bids.first()?;
    let (ask_px, ask_sz) = *asks.first()?;
    if ask_px <= bid_px {
        return None;
    }
    Some(NormalizedLegBook {
        source_ms: book.timestamp_ms,
        receipt_ms: book.timestamp_ms,
        bid_px,
        bid_sz,
        ask_px,
        ask_sz,
        bids,
        asks,
    })
}

/// Convert compiled `PerpFrame` snapshots into paired `BasisReplayFrame`s for `BasisCoreEngine`.
pub fn basis_frames_from_perp_frames(
    frames: &[PerpFrame],
    primary_leg: usize,
    primary_base_per_contract: Decimal,
    hedge_base_per_contract: Decimal,
    default_regime: SessionRegime,
) -> Result<Vec<BasisReplayFrame>> {
    ensure!(primary_leg <= 1, "primary_leg must be 0 or 1");
    ensure!(
        primary_base_per_contract > Decimal::ZERO && hedge_base_per_contract > Decimal::ZERO,
        "base_per_contract multipliers must be > 0"
    );
    let hedge_leg = 1 - primary_leg;
    let mut out = Vec::with_capacity(frames.len());
    let mut prev_ms = 0_u64;
    for (idx, frame) in frames.iter().enumerate() {
        ensure!(frame.now_ms > 0, "frame {idx}: now_ms must be > 0");
        if prev_ms > 0 {
            ensure!(
                frame.now_ms > prev_ms,
                "frame {idx}: non-increasing timestamp"
            );
        }
        prev_ms = frame.now_ms;
        let Some(primary) = perp_book_to_leg_book(
            frame.now_ms,
            &frame.legs[primary_leg].book,
            primary_base_per_contract,
        ) else {
            continue;
        };
        let Some(hedge) = perp_book_to_leg_book(
            frame.now_ms,
            &frame.legs[hedge_leg].book,
            hedge_base_per_contract,
        ) else {
            continue;
        };
        let oracle_px = [
            frame.reference,
            frame.legs[hedge_leg].oracle,
            frame.legs[primary_leg].oracle,
        ]
        .into_iter()
        .find_map(|o| {
            (o.timestamp_ms > 0 && o.timestamp_ms <= frame.now_ms && o.price > Decimal::ZERO)
                .then_some(o.price)
        });
        let funding_clock = (|| -> Option<FundingClockSample> {
            let p_fc = frame.legs[primary_leg].forecast.as_ref()?;
            let h_fc = frame.legs[hedge_leg].forecast.as_ref()?;
            if p_fc.observed_at_ms == 0
                || p_fc.observed_at_ms > frame.now_ms
                || h_fc.observed_at_ms == 0
                || h_fc.observed_at_ms > frame.now_ms
            {
                return None;
            }
            let p_pt = p_fc
                .payments
                .iter()
                .filter(|pt| pt.at_ms >= frame.now_ms)
                .min_by_key(|pt| pt.at_ms)?;
            let h_pt = h_fc
                .payments
                .iter()
                .filter(|pt| pt.at_ms >= frame.now_ms)
                .min_by_key(|pt| pt.at_ms)?;
            let p_bps = p_pt.rate.to_f64()? * 10_000.0;
            let h_bps = h_pt.rate.to_f64()? * 10_000.0;
            if !p_bps.is_finite()
                || !h_bps.is_finite()
                || p_bps.abs() > 500.0
                || h_bps.abs() > 500.0
            {
                return None;
            }
            let next_settlement_ms = p_pt.at_ms.min(h_pt.at_ms);
            Some(FundingClockSample {
                next_settlement_ms,
                primary_funding_bps_per_period: if p_pt.at_ms == next_settlement_ms {
                    p_bps
                } else {
                    0.0
                },
                hedge_funding_bps_per_period: if h_pt.at_ms == next_settlement_ms {
                    h_bps
                } else {
                    0.0
                },
            })
        })();
        out.push(BasisReplayFrame {
            now_ms: frame.now_ms,
            primary,
            hedge,
            reference_oracle_px: oracle_px,
            regime: default_regime,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
        });
    }
    ensure!(
        !out.is_empty(),
        "no tradable paired basis frames converted from perp frames"
    );
    Ok(out)
}

/// Offline CLI loader & evaluator for `cross_venue basis-replay <CONFIG> <TAPE>`.
pub fn run_basis_tape_file(config_path: &Path, tape_path: &Path) -> Result<BasisReplayReport> {
    ensure!(
        config_path.is_file(),
        "config file '{}' does not exist or is not a file",
        config_path.display()
    );
    let raw_cfg = fs::read_to_string(config_path)
        .with_context(|| format!("read basis config '{}'", config_path.display()))?;
    let cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
        .with_context(|| format!("parse BasisReplayConfig '{}'", config_path.display()))?;
    cfg.validate()?;
    let perp_frames = load_perp_frames_from_path(tape_path)?;
    let mut basis_frames = basis_frames_from_perp_frames(
        &perp_frames,
        0,
        Decimal::ONE,
        Decimal::ONE,
        cfg.tape_session_regime,
    )?;
    basis_frames
        .retain(|f| f.now_ms >= cfg.window.warmup_start_ms && f.now_ms <= cfg.window.drain_end_ms);
    ensure!(
        !basis_frames.is_empty(),
        "no paired basis frames inside configured replay window"
    );
    run_continuous_basis_replay(&cfg, &basis_frames)
}

/// Paired synthetic diagnostic comparing classic hedge-leg fallback vs `PreferReduceOnlySurvivingLeg`
/// ADL protection & mandatory reference-oracle entry gating.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisBenchmarkReport {
    pub disclaimer: String,
    pub classic_hedge_arm: BasisReplayReport,
    pub adl_shielded_arm: BasisReplayReport,
}

fn dec_s(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap_or(Decimal::ONE)
}

/// Deterministic offline benchmark for `cross_venue basis-bench`.
pub fn run_basis_benchmark() -> Result<BasisBenchmarkReport> {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000_000,
        eval_start_ms: 1_002_000,
        eval_end_ms: 1_020_000,
        drain_end_ms: 1_025_000,
    };

    let mut frames = Vec::new();
    for step in 0..=25_u64 {
        let now_ms = 1_000_000 + step * 1_000;
        let (p_bid, p_ask, h_bid, h_ask, oracle, adl_shock) = if (3..=5).contains(&step) {
            // Valid +18 bp entry dislocation aligned with oracle.
            ("99.90", "99.92", "100.10", "100.12", "100.00", None)
        } else if step == 7 {
            // Sudden 40% ADL cut on the profitable short Hedge leg!
            (
                "100.00",
                "100.02",
                "100.00",
                "100.02",
                "100.00",
                Some(AdlShockEvent {
                    leg: PairedLeg::Hedge,
                    cut_fraction: 0.40,
                }),
            )
        } else if (11..=13).contains(&step) {
            // Dislocated oracle trap (+45 bp oracle skew while spread looks attractive).
            ("99.90", "99.92", "100.12", "100.14", "100.45", None)
        } else if step >= 15 {
            // Exit spread convergence.
            ("100.05", "100.07", "99.99", "100.01", "100.03", None)
        } else {
            ("99.99", "100.01", "99.99", "100.01", "100.00", None)
        };

        frames.push(BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(p_bid),
                dec_s("20"),
                dec_s(p_ask),
                dec_s("20"),
            )?,
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(h_bid),
                dec_s("20"),
                dec_s(h_ask),
                dec_s("20"),
            )?,
            reference_oracle_px: Some(dec_s(oracle)),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
        });
    }

    let base_core = BasisCoreConfig {
        primary_venue_id: "venue_a".into(),
        hedge_venue_id: "venue_b".into(),
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 35.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 200.0,
        max_notional_usd: 400.0,
        max_order_usd: 250.0,
        max_total_notional_usd: 400.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 2.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 3_600_000,
        max_primary_book_age_ms: 250,
        max_hedge_book_age_ms: 2_000,
        max_venue_clock_skew_ms: 2_000,
        slippage_bps: 8.0,
        max_oracle_divergence_bps: 25.0,
        require_reference_oracle_for_entry: true,
        residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
        adl_delta_breaker: AdlDeltaBreakerConfig::default(),
        kalman_basis: None,
        funding_settlement: Default::default(),
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 0.5,
    };
    let constraints = BasisLegConstraints {
        primary_step_size: dec_s("0.01"),
        primary_min_order_size: dec_s("0.01"),
        primary_min_order_notional_usd: 5.0,
        hedge_step_size: dec_s("0.01"),
        hedge_min_order_size: dec_s("0.01"),
        hedge_min_order_notional_usd: 10.0,
    };

    let mut classic_core = base_core.clone();
    classic_core.residual_policy = ResidualRecoveryPolicy::PreferHedgeVenue;
    classic_core.max_oracle_divergence_bps = 100.0;
    classic_core.require_reference_oracle_for_entry = false;

    let classic_cfg = BasisReplayConfig {
        core: classic_core,
        constraints,
        window,
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 2.0,
        hedge_taker_fee_bps: 2.0,
        tape_session_regime: default_tape_session_regime(),
        execution_latency: Default::default(),
    };
    let shielded_cfg = BasisReplayConfig {
        core: base_core,
        constraints,
        window,
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 2.0,
        hedge_taker_fee_bps: 2.0,
        tape_session_regime: default_tape_session_regime(),
        execution_latency: Default::default(),
    };

    let classic_hedge_arm = run_continuous_basis_replay(&classic_cfg, &frames)?;
    let adl_shielded_arm = run_continuous_basis_replay(&shielded_cfg, &frames)?;

    Ok(BasisBenchmarkReport {
        disclaimer: "synthetic_diagnostic_not_10h_oos_evidence".into(),
        classic_hedge_arm,
        adl_shielded_arm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basis_benchmark_uses_surviving_leg_reduce_only_and_blocks_oracle_trap() {
        let report = run_basis_benchmark().unwrap();
        assert!(!report.adl_shielded_arm.is_full_10h_continuous);
        assert_eq!(report.adl_shielded_arm.non_reduce_only_residual_orders, 0);
        assert!(report.adl_shielded_arm.primary_adl_reduce_only_fills > 0);
        assert!(report.adl_shielded_arm.oracle_blocked_ticks > 0);
        assert!(report.classic_hedge_arm.non_reduce_only_residual_orders > 0);
    }

    #[test]
    fn basis_replay_enforces_694_ten_hour_continuous_coverage_and_fail_closed_inputs() {
        let cfg = BasisReplayConfig {
            core: BasisCoreConfig {
                primary_venue_id: "a".into(),
                hedge_venue_id: "b".into(),
                entry_bp: 10.0,
                exit_bp: 0.0,
                max_entry_bp: 35.0,
                persist_ms: 0,
                post_trade_refresh_lock: false,
                clip_usd: 50.0,
                max_notional_usd: 100.0,
                max_order_usd: 100.0,
                max_total_notional_usd: 100.0,
                ladder_floor_frac: 0.25,
                ladder_scale_bps: 2.0,
                ladder_convex_power: 1.0,
                max_hold_ms: 3_600_000,
                max_primary_book_age_ms: 250,
                max_hedge_book_age_ms: 2_000,
                max_venue_clock_skew_ms: 2_000,
                slippage_bps: 8.0,
                max_oracle_divergence_bps: 25.0,
                require_reference_oracle_for_entry: true,
                residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
                adl_delta_breaker: AdlDeltaBreakerConfig::default(),
                kalman_basis: None,
                funding_settlement: Default::default(),
                multi_oracle: None,
                latency_budget: Default::default(),
                spread_cost_entry_coeff: 0.0,
                primary_entry_fee_bps: 0.0,
                primary_exit_fee_bps: 0.0,
                hedge_entry_fee_bps: 0.0,
                hedge_exit_fee_bps: 0.0,
                fee_rebate_bps: 0.0,
                take_fraction: 0.5,
            },
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 2_000 + FULL_10H_CONTINUOUS_MS,
                drain_end_ms: 2_000 + FULL_10H_CONTINUOUS_MS,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 2.0,
            hedge_taker_fee_bps: 2.0,
            tape_session_regime: SessionRegime::OffHours,
            execution_latency: Default::default(),
        };
        let make_frame = |now_ms: u64, adl_shock: Option<AdlShockEvent>| BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("100.0"),
                dec_s("5"),
                dec_s("100.1"),
                dec_s("5"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s("100.0"),
                dec_s("5"),
                dec_s("100.1"),
                dec_s("5"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.05")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
        };

        // Gapped endpoints spanning 10h MUST report `is_full_10h_continuous == false`.
        let gapped = vec![
            make_frame(2_000, None),
            make_frame(2_000 + FULL_10H_CONTINUOUS_MS, None),
        ];
        let rep_gapped = run_continuous_basis_replay(&cfg, &gapped).unwrap();
        assert!(!rep_gapped.is_full_10h_continuous);

        // Dense 60s cadence across full 10h reports `is_full_10h_continuous == true`.
        let dense: Vec<BasisReplayFrame> = (0..=600_u64)
            .map(|i| make_frame(2_000 + i * 60_000, None))
            .collect();
        let rep_dense = run_continuous_basis_replay(&cfg, &dense).unwrap();
        assert!(rep_dense.is_full_10h_continuous);

        // Regressed clock and invalid ADL cut_fraction fail closed.
        assert!(
            run_continuous_basis_replay(&cfg, &[make_frame(3_000, None), make_frame(2_500, None)])
                .is_err()
        );
        assert!(
            run_continuous_basis_replay(
                &cfg,
                &[make_frame(
                    2_500,
                    Some(AdlShockEvent {
                        leg: PairedLeg::Hedge,
                        cut_fraction: 1.5,
                    }),
                )]
            )
            .is_err()
        );
    }

    #[test]
    fn basis_replay_blocks_warmup_entries_enforces_reduce_only_direction_and_respects_regime() {
        let cfg = BasisReplayConfig {
            core: BasisCoreConfig {
                primary_venue_id: "a".into(),
                hedge_venue_id: "b".into(),
                entry_bp: 10.0,
                exit_bp: 0.0,
                max_entry_bp: 35.0,
                persist_ms: 0,
                post_trade_refresh_lock: false,
                clip_usd: 200.0,
                max_notional_usd: 400.0,
                max_order_usd: 250.0,
                max_total_notional_usd: 400.0,
                ladder_floor_frac: 0.25,
                ladder_scale_bps: 2.0,
                ladder_convex_power: 1.0,
                max_hold_ms: 3_600_000,
                max_primary_book_age_ms: 250,
                max_hedge_book_age_ms: 2_000,
                max_venue_clock_skew_ms: 2_000,
                slippage_bps: 8.0,
                max_oracle_divergence_bps: 25.0,
                require_reference_oracle_for_entry: true,
                residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
                adl_delta_breaker: AdlDeltaBreakerConfig::default(),
                kalman_basis: None,
                funding_settlement: Default::default(),
                multi_oracle: None,
                latency_budget: Default::default(),
                spread_cost_entry_coeff: 0.0,
                primary_entry_fee_bps: 0.0,
                primary_exit_fee_bps: 0.0,
                hedge_entry_fee_bps: 0.0,
                hedge_exit_fee_bps: 0.0,
                fee_rebate_bps: 0.0,
                take_fraction: 0.5,
            },
            constraints: BasisLegConstraints {
                primary_step_size: dec_s("0.01"),
                primary_min_order_size: dec_s("0.01"),
                primary_min_order_notional_usd: 5.0,
                hedge_step_size: dec_s("0.01"),
                hedge_min_order_size: dec_s("0.01"),
                hedge_min_order_notional_usd: 10.0,
            },
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 10_000,
                drain_end_ms: 12_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 2.0,
            hedge_taker_fee_bps: 2.0,
            tape_session_regime: SessionRegime::OffHours,
            execution_latency: Default::default(),
        };

        // Strong >10 bp dislocation inside warmup window (now_ms < eval_start_ms) must NOT open.
        let warmup_frame = BasisReplayFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                dec_s("99.90"),
                dec_s("20"),
                dec_s("99.92"),
                dec_s("20"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                dec_s("100.10"),
                dec_s("20"),
                dec_s("100.12"),
                dec_s("20"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
        };
        let rep = run_continuous_basis_replay(&cfg, &[warmup_frame]).unwrap();
        assert_eq!(rep.warmup_ticks, 1);
        assert_eq!(rep.eval_ticks, 0);
        assert_eq!(rep.entries_filled, 0);
        assert_eq!(rep.fees_usd, 0.0);
        assert_eq!(rep.terminal_inv_primary, 0.0);
        assert_eq!(rep.terminal_inv_hedge, 0.0);

        // Reduce-only direction helper never allows same-sign expansion or flat increase.
        assert_eq!(reducible_qty(Decimal::ZERO, true), Decimal::ZERO);
        assert_eq!(reducible_qty(Decimal::ZERO, false), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("2"), true), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("-2"), false), Decimal::ZERO);
        assert_eq!(reducible_qty(dec_s("2"), false), dec_s("2"));
        assert_eq!(reducible_qty(dec_s("-2"), true), dec_s("2"));

        // Crossed/non-positive books fail closed.
        let crossed = BasisReplayFrame {
            now_ms: 2_500,
            primary: NormalizedLegBook {
                source_ms: 2_500,
                receipt_ms: 2_500,
                bid_px: dec_s("100.20"),
                bid_sz: dec_s("5"),
                ask_px: dec_s("100.10"),
                ask_sz: dec_s("5"),
                bids: vec![(dec_s("100.20"), dec_s("5"))],
                asks: vec![(dec_s("100.10"), dec_s("5"))],
            },
            hedge: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                dec_s("100.00"),
                dec_s("5"),
                dec_s("100.10"),
                dec_s("5"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.05")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
        };
        assert!(run_continuous_basis_replay(&cfg, &[crossed]).is_err());

        // Tape conversion respects caller-provided regime instead of fabricating UsRth.
        let perp_frames =
            load_perp_frames_from_path(Path::new("examples/crypto_funding_paper.json")).unwrap();
        let converted = basis_frames_from_perp_frames(
            &perp_frames,
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        assert!(
            converted
                .iter()
                .all(|f| f.regime == SessionRegime::OffHours)
        );
        // Causal funding_clock + leg oracle fallback extracted safely from PerpFrame fixture.
        assert!(converted.iter().any(|f| f.funding_clock.is_some()));
        assert!(converted.iter().all(|f| f.reference_oracle_px.is_some()));
    }

    #[test]
    fn basis_frames_isolates_asynchronous_dual_leg_funding_clocks() {
        use crate::strategy::relative_value::{FundingForecast, FundingPoint};

        let perp_frames =
            load_perp_frames_from_path(Path::new("examples/crypto_funding_paper.json")).unwrap();
        let mut frame = perp_frames
            .into_iter()
            .find(|f| {
                basis_frames_from_perp_frames(
                    std::slice::from_ref(f),
                    0,
                    Decimal::ONE,
                    Decimal::ONE,
                    SessionRegime::OffHours,
                )
                .is_ok()
            })
            .unwrap();
        let now = frame.now_ms;
        let pt = |at_ms: u64, rate_bps: i64| FundingPoint {
            at_ms,
            rate: Decimal::new(rate_bps, 4),
            uncertainty_bps: Decimal::ZERO,
            oracle_price: Decimal::ONE,
        };
        let fc = |payments: Vec<FundingPoint>| FundingForecast {
            observed_at_ms: now,
            payments,
        };

        // 1. Primary settles earlier (at now + 1_000, paying +3 bp) while hedge settles later
        // (at now + 60_000, receiving +5 bp): at primary's settlement, hedge cashflow MUST be 0.0!
        frame.legs[0].forecast = Some(fc(vec![
            pt(now + 120_000, 8),
            pt(now - 1, 9),
            pt(now + 1_000, 3),
        ]));
        frame.legs[1].forecast = Some(fc(vec![pt(now + 60_000, 5)]));
        let converted = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock1 = converted[0].funding_clock.unwrap();
        assert_eq!(clock1.next_settlement_ms, now + 1_000);
        assert!((clock1.primary_funding_bps_per_period - 3.0).abs() < 1e-9);
        assert!(clock1.hedge_funding_bps_per_period.abs() < 1e-12);

        // Verify BasisCoreEngine computes -3.0 bp carry (blocks adverse entry inside blackout)
        // rather than +2.0 bp (which would have falsely allowed entry!).
        let mut core_cfg = BasisCoreConfig {
            primary_venue_id: "a".into(),
            hedge_venue_id: "b".into(),
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 35.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 100.0,
            max_notional_usd: 500.0,
            max_order_usd: 250.0,
            max_total_notional_usd: 500.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 2.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 3_600_000,
            max_primary_book_age_ms: 10_000,
            max_hedge_book_age_ms: 10_000,
            max_venue_clock_skew_ms: 2_000,
            slippage_bps: 8.0,
            max_oracle_divergence_bps: 50.0,
            require_reference_oracle_for_entry: true,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: crate::strategy::basis_core::FundingSettlementConfig {
                enabled: true,
                pre_settlement_blackout_ms: 5_000,
                adverse_funding_block_bps: 0.5,
                funding_exit_weight: 1.0,
                max_exit_bp_adjust: 10.0,
            },
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.0,
            primary_exit_fee_bps: 0.0,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 0.5,
        };
        core_cfg.require_reference_oracle_for_entry = false;
        let mut engine = BasisCoreEngine::new(core_cfg, BasisLegConstraints::default()).unwrap();
        let dl = DailyLossGuard::open(None, 0.05, 1_000.0, sim_utc_day(now)).unwrap();
        let p_book = NormalizedLegBook::from_l1(
            now,
            now,
            dec_s("99.90"),
            dec_s("10"),
            dec_s("99.92"),
            dec_s("10"),
        )
        .unwrap();
        let h_book = NormalizedLegBook::from_l1(
            now,
            now,
            dec_s("100.10"),
            dec_s("10"),
            dec_s("100.12"),
            dec_s("10"),
        )
        .unwrap();
        let act = engine.on_books_with_context(
            now,
            &p_book,
            &h_book,
            &dl,
            true,
            None,
            SessionRegime::OffHours,
            BasisMarketContext {
                funding_clock: Some(clock1),
                ..BasisMarketContext::default()
            },
        );
        assert_eq!(
            act,
            BasisCoreAction::Hold {
                reason: "funding_blackout_adverse_carry"
            }
        );

        // 2. Hedge settles at `now` while primary is later -> primary cashflow MUST be 0.0.
        frame.legs[1].forecast = Some(fc(vec![pt(now, 5), pt(now + 60_000, 2)]));
        let c2 = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock2 = c2[0].funding_clock.unwrap();
        assert_eq!(clock2.next_settlement_ms, now);
        assert!(clock2.primary_funding_bps_per_period.abs() < 1e-12);
        assert!((clock2.hedge_funding_bps_per_period - 5.0).abs() < 1e-9);

        // 3. Synchronized settlement (`at_ms == now + 1_000` on both) preserves both cashflows.
        frame.legs[1].forecast = Some(fc(vec![pt(now + 1_000, 5)]));
        let c3 = basis_frames_from_perp_frames(
            std::slice::from_ref(&frame),
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        let clock3 = c3[0].funding_clock.unwrap();
        assert_eq!(clock3.next_settlement_ms, now + 1_000);
        assert!((clock3.primary_funding_bps_per_period - 3.0).abs() < 1e-9);
        assert!((clock3.hedge_funding_bps_per_period - 5.0).abs() < 1e-9);

        // 4. Future forecast timestamp fails closed to None.
        let mut future = frame;
        future.legs[1].forecast.as_mut().unwrap().observed_at_ms = now + 1;
        let c4 = basis_frames_from_perp_frames(
            &[future],
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        assert!(c4[0].funding_clock.is_none());

        // 5. Verify P0 normalized metrics in BasisReplayReport on benchmark.
        let bench = run_basis_benchmark().unwrap();
        assert!(bench.adl_shielded_arm.traded_notional_usd > 0.0);
        assert_eq!(
            bench.adl_shielded_arm.net_per_roundtrip_usd,
            Some(bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.exits_filled as f64)
        );
        assert_eq!(
            bench.adl_shielded_arm.net_to_fee_ratio,
            Some(bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.fees_usd)
        );
        assert_eq!(
            bench.adl_shielded_arm.net_per_notional_bps,
            Some(
                (bench.adl_shielded_arm.net_cash_usd / bench.adl_shielded_arm.traded_notional_usd)
                    * 10_000.0
            )
        );
    }

    #[test]
    fn basis_replay_prices_multi_level_ioc_fills_at_l2_vwap_not_l1_touch() {
        let cfg = BasisReplayConfig {
            core: BasisCoreConfig {
                primary_venue_id: "a".into(),
                hedge_venue_id: "b".into(),
                entry_bp: 10.0,
                exit_bp: 0.0,
                max_entry_bp: 50.0,
                persist_ms: 0,
                post_trade_refresh_lock: false,
                clip_usd: 110.0,
                max_notional_usd: 120.0,
                max_order_usd: 120.0,
                max_total_notional_usd: 120.0,
                ladder_floor_frac: 0.25,
                ladder_scale_bps: 0.0,
                ladder_convex_power: 1.0,
                max_hold_ms: 3_600_000,
                max_primary_book_age_ms: 250,
                max_hedge_book_age_ms: 2_000,
                max_venue_clock_skew_ms: 2_000,
                slippage_bps: 50.0,
                max_oracle_divergence_bps: 25.0,
                require_reference_oracle_for_entry: true,
                residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
                adl_delta_breaker: AdlDeltaBreakerConfig::default(),
                kalman_basis: None,
                funding_settlement: Default::default(),
                multi_oracle: None,
                latency_budget: Default::default(),
                spread_cost_entry_coeff: 0.0,
                primary_entry_fee_bps: 0.0,
                primary_exit_fee_bps: 0.0,
                hedge_entry_fee_bps: 0.0,
                hedge_exit_fee_bps: 0.0,
                fee_rebate_bps: 0.0,
                take_fraction: 1.0,
            },
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 4_000,
                drain_end_ms: 5_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 0.0,
            hedge_taker_fee_bps: 0.0,
            tape_session_regime: SessionRegime::OffHours,
            execution_latency: Default::default(),
        };

        // Entry frame (t=2_000): primary L1=100.00 (0.4), L2=100.05 (0.6, +14.99 bp >= 10 bp) => 1.0 VWAP = 100.03.
        // Hedge L1 bid=100.20 (5.0). L1-priced replay would record entry at 100.00; L2 VWAP records 100.03.
        let mut p_entry = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            dec_s("99.90"),
            dec_s("5"),
            dec_s("100.00"),
            dec_s("0.4"),
        )
        .unwrap();
        p_entry.asks = vec![
            (dec_s("100.00"), dec_s("0.4")),
            (dec_s("100.05"), dec_s("0.6")),
        ];
        let h_entry = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            dec_s("100.20"),
            dec_s("5"),
            dec_s("100.22"),
            dec_s("5"),
        )
        .unwrap();

        // Exit frame (t=3_000): primary L1=100.20 (0.25), L2=100.00 (0.75) => 1.0 VWAP = 100.05.
        // Hedge L1 ask=100.20 (5.0). Net PnL = (100.05 - 100.03) + (100.20 - 100.20) = +0.02 USD
        // (whereas buggy L1-touch pricing would claim +0.20 USD).
        let mut p_exit = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            dec_s("100.20"),
            dec_s("0.25"),
            dec_s("100.22"),
            dec_s("5"),
        )
        .unwrap();
        p_exit.bids = vec![
            (dec_s("100.20"), dec_s("0.25")),
            (dec_s("100.00"), dec_s("0.75")),
        ];
        let h_exit = NormalizedLegBook::from_l1(
            3_000,
            3_000,
            dec_s("100.18"),
            dec_s("5"),
            dec_s("100.20"),
            dec_s("5"),
        )
        .unwrap();

        let frames = vec![
            BasisReplayFrame {
                now_ms: 2_000,
                primary: p_entry,
                hedge: h_entry,
                reference_oracle_px: Some(dec_s("100.10")),
                regime: SessionRegime::OffHours,
                primary_lease_ok: true,
                adl_shock: None,
                funding_clock: None,
                hedge_rtt_ms: None,
                realized_vol_bps_per_sqrt_s: None,
            },
            BasisReplayFrame {
                now_ms: 3_000,
                primary: p_exit,
                hedge: h_exit,
                reference_oracle_px: Some(dec_s("100.20")),
                regime: SessionRegime::OffHours,
                primary_lease_ok: true,
                adl_shock: None,
                funding_clock: None,
                hedge_rtt_ms: None,
                realized_vol_bps_per_sqrt_s: None,
            },
        ];

        let report = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(report.entries_filled, 1);
        assert_eq!(report.exits_filled, 1);
        assert!(report.terminal_inv_primary.abs() <= 1e-12);
        assert!(report.terminal_inv_hedge.abs() <= 1e-12);
        // Primary buy 100.03 + Hedge sell 100.20 + Primary sell 100.05 + Hedge buy 100.20 = 400.48.
        assert!((report.traded_notional_usd - 400.48).abs() <= 1e-9);
        assert!((report.realized_pnl_usd - 0.02).abs() <= 1e-9);
        assert!((report.net_cash_usd - 0.02).abs() <= 1e-9);
    }

    fn latency_test_base_config() -> BasisReplayConfig {
        BasisReplayConfig {
            core: BasisCoreConfig {
                primary_venue_id: "arcus".into(),
                hedge_venue_id: "lighter".into(),
                entry_bp: 10.0,
                exit_bp: 0.0,
                max_entry_bp: 40.0,
                persist_ms: 0,
                post_trade_refresh_lock: false,
                clip_usd: 100.0,
                max_notional_usd: 100.0,
                max_order_usd: 100.0,
                max_total_notional_usd: 100.0,
                ladder_floor_frac: 0.25,
                ladder_scale_bps: 0.0,
                ladder_convex_power: 1.0,
                max_hold_ms: 3_600_000,
                max_primary_book_age_ms: 5_000,
                max_hedge_book_age_ms: 5_000,
                max_venue_clock_skew_ms: 5_000,
                slippage_bps: 8.0,
                max_oracle_divergence_bps: 50.0,
                require_reference_oracle_for_entry: false,
                residual_policy: ResidualRecoveryPolicy::PreferHedgeVenue,
                adl_delta_breaker: AdlDeltaBreakerConfig::default(),
                kalman_basis: None,
                funding_settlement: Default::default(),
                multi_oracle: None,
                latency_budget: Default::default(),
                spread_cost_entry_coeff: 0.0,
                primary_entry_fee_bps: 0.0,
                primary_exit_fee_bps: 0.0,
                hedge_entry_fee_bps: 0.0,
                hedge_exit_fee_bps: 0.0,
                fee_rebate_bps: 0.0,
                take_fraction: 1.0,
            },
            constraints: BasisLegConstraints::default(),
            window: ReplayWindowSpec {
                warmup_start_ms: 1_000,
                eval_start_ms: 2_000,
                eval_end_ms: 10_000,
                drain_end_ms: 12_000,
            },
            initial_capital_usd: 1_000.0,
            daily_loss_limit_pct: 0.05,
            primary_taker_fee_bps: 0.0,
            hedge_taker_fee_bps: 0.0,
            tape_session_regime: SessionRegime::OffHours,
            execution_latency: ReplayExecutionLatencyConfig::default(),
        }
    }

    fn mk_frame(
        now_ms: u64,
        p_bid: &str,
        p_ask: &str,
        h_bid: &str,
        h_ask: &str,
        hedge_rtt_ms: Option<f64>,
    ) -> BasisReplayFrame {
        BasisReplayFrame {
            now_ms,
            primary: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(p_bid),
                dec_s("10"),
                dec_s(p_ask),
                dec_s("10"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                dec_s(h_bid),
                dec_s("10"),
                dec_s(h_ask),
                dec_s("10"),
            )
            .unwrap(),
            reference_oracle_px: Some(dec_s("100.00")),
            regime: SessionRegime::OffHours,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms,
            realized_vol_bps_per_sqrt_s: None,
        }
    }

    #[test]
    fn basis_replay_300ms_taker_delay_executes_on_delayed_book_and_records_miss() {
        // At t=2000, +20bp dislocation (Arcus ask 99.90, Lighter bid 100.12).
        // By t=2300 (300ms Lighter speed-bump arrival), Lighter bid has fallen to 99.95
        // (below hedge_limit_px ~100.04) -> delayed hedge misses, whereas 0ms fills cleanly!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "99.98", "100.00", "99.95", "99.97", None),
            mk_frame(2_300, "99.98", "100.00", "99.95", "99.97", None),
            mk_frame(2_600, "99.98", "100.00", "99.95", "99.97", None),
        ];

        let zero_delay = run_continuous_basis_replay(&latency_test_base_config(), &frames).unwrap();
        assert_eq!(zero_delay.entries_filled, 1);
        assert_eq!(zero_delay.delayed_order_misses, 0);
        assert_eq!(zero_delay.hedge_residual_fills, 0);

        let mut cfg_300 = latency_test_base_config();
        cfg_300.execution_latency.hedge_order_delay_ms = 300;
        let delayed = run_continuous_basis_replay(&cfg_300, &frames).unwrap();
        assert_eq!(delayed.entries_filled, 1);
        assert!(delayed.delayed_order_misses >= 1);
        assert!(delayed.hedge_residual_fills >= 1);
        assert!(delayed.max_unplanned_residual_ms >= 300);
        assert!(delayed.net_cash_usd < zero_delay.net_cash_usd);
    }

    #[test]
    fn basis_replay_cancel_cooldown_and_latency_budget_block_entries_while_exits_stay_open() {
        // Cycle 1: enter at t=2000, exit at t=2100.
        // Cycle 2: dislocation reappears at t=2200 (only 100ms after t=2100 exit) -> blocked by 300ms cancel cooldown!
        // Dislocation persists at t=2500 (400ms after t=2100) -> allowed!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", Some(50.0)),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_500, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_900, "100.05", "100.07", "99.95", "99.97", Some(50.0)),
        ];

        let no_cd = run_continuous_basis_replay(&latency_test_base_config(), &frames).unwrap();
        assert_eq!(no_cd.entries_filled, 2);
        assert_eq!(no_cd.exits_filled, 2);
        assert_eq!(no_cd.latency_blocked_entries, 0);

        let mut cfg_cd = latency_test_base_config();
        cfg_cd.execution_latency.cancel_delay_ms = 300;
        let with_cd = run_continuous_basis_replay(&cfg_cd, &frames).unwrap();
        assert_eq!(with_cd.entries_filled, 2);
        assert_eq!(with_cd.exits_filled, 2);
        assert_eq!(with_cd.latency_blocked_entries, 1);

        // LatencyBudgetConfig (max_entry_rtt_ms=250): entry blocked at 300ms RTT, but existing position still exits!
        let mut cfg_lb = latency_test_base_config();
        cfg_lb.core.latency_budget.enabled = true;
        cfg_lb.core.latency_budget.max_entry_rtt_ms = 250.0;
        let lb_frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", Some(50.0)),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", Some(300.0)),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", Some(300.0)),
        ];
        let lb_rep = run_continuous_basis_replay(&cfg_lb, &lb_frames).unwrap();
        assert_eq!(lb_rep.entries_filled, 1);
        assert_eq!(lb_rep.exits_filled, 1);
        assert!(lb_rep.terminal_inv_primary.abs() <= 1e-12);
    }

    #[test]
    fn basis_replay_order_budget_blocks_entries_at_soft_cap_while_exits_stay_exempt() {
        // Soft cap = floor(4 * 50%) = 2 dispatches per 60s window.
        // Entry 1 (t=2000, weight=1), Exit 1 (t=2100, weight=2 -> reaches soft cap 2).
        // Entry 2 (t=2200) must be blocked by rate-limit soft cap; Entry 1 still exited cleanly!
        let frames = vec![
            mk_frame(2_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(2_100, "100.05", "100.07", "99.95", "99.97", None),
            mk_frame(2_200, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(63_000, "99.88", "99.90", "100.12", "100.14", None),
            mk_frame(63_100, "100.05", "100.07", "99.95", "99.97", None),
        ];

        let mut cfg = latency_test_base_config();
        cfg.window.eval_end_ms = 65_000;
        cfg.window.drain_end_ms = 66_000;
        cfg.execution_latency.order_budget = Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 4,
            entry_soft_cap_pct: 50,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        });

        let rep = run_continuous_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(rep.rate_limit_blocked_entries, 1);
        // After the 60s window slides past t=2100 (at t=63000), Cycle 2 enters and exits cleanly!
        assert_eq!(rep.entries_filled, 2);
        assert_eq!(rep.exits_filled, 2);
        assert!(rep.terminal_inv_primary.abs() <= 1e-12);
    }
}
