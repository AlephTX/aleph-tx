//! Causal two-leg offline simulator for `PassiveInternalizeController` (`P1-HFT`).
//!
//! Enforces `E1` pessimistic FIFO queue + cancel windows, `E2` `LighterStandardBudget` + HIP-3
//! Growth limits, `L4` projected open-in-flight tracking, and `L5` cycle MAE/MFE/EndTradeDrawdown.

#[path = "passive_internalize_sim_book.rs"]
pub(crate) mod sim_book;
pub use sim_book::{
    CycleExcursionSummary, PassiveSimConfig, PassiveSimFrame, PassiveSimReport, SimLegSpec,
};

use sim_book::{
    FillKind, SIM_QTY_EPS, SimRestingOrder, SlotEvents, available_ioc_depth, cancel_if_present,
    floor_qty, mid_f64, step_slot_with_depletion,
};

use crate::order_budget::{BudgetDecision, LighterStandardBudget, LighterTxType, OrderIntentClass};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::basis_replay::{BookDepletionMode, LegBookDepletion};
use crate::strategy::defense_fsm::DefenseState;
use crate::strategy::passive_internalize::{
    InternalizeDecision, InternalizeTickInput, PairLeg, PassiveInternalizeController,
    ProjectedExposureTracker, QuoteDirective, Zone2EscapeReason,
};
use anyhow::{Result, ensure};
use rust_decimal::prelude::ToPrimitive;
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, Default)]
struct ActiveCycleExcursion {
    active: bool,
    baseline_equity_usd: f64,
    peak_pnl_usd: f64,
    trough_pnl_usd: f64,
}

/// Execute causal two-leg simulation over time-ordered `PassiveSimFrame`s (`E1 + E2 + L4 + L5`).
pub fn run_passive_internalize_sim(
    cfg: &PassiveSimConfig,
    frames: &[PassiveSimFrame],
) -> Result<PassiveSimReport> {
    cfg.validate()?;
    ensure!(
        !frames.is_empty(),
        "passive sim requires at least one frame"
    );

    let mut ctrl = PassiveInternalizeController::new(cfg.strategy, cfg.spec)?;
    let mut lighter_budget = LighterStandardBudget::new(cfg.lighter_soft_cap_per_min, 60_000, 3)?;
    let mut hip3_req_window: VecDeque<u64> = VecDeque::new();

    let mut p_bid: Option<SimRestingOrder> = None;
    let mut p_ask: Option<SimRestingOrder> = None;
    let mut h_bid: Option<SimRestingOrder> = None;
    let mut h_ask: Option<SimRestingOrder> = None;
    let mut primary_dep = LegBookDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);
    let mut hedge_dep = LegBookDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);

    let mut sim = SimAccounting::new(cfg.initial_capital_usd);
    let mut prev_ms = 0_u64;

    for frame in frames {
        ensure!(
            frame.now_ms > prev_ms,
            "frames must have strictly increasing now_ms"
        );
        prev_ms = frame.now_ms;

        let p_mid = mid_f64(&frame.primary);
        let h_mid = mid_f64(&frame.hedge);
        let eq_pre_fill = sim.mark_to_market_equity(p_mid, h_mid);
        let _ = primary_dep.sync_book(&frame.primary);
        let _ = hedge_dep.sync_book(&frame.hedge);

        for (leg, slot_opt, book, spec) in [
            (
                PairLeg::Primary,
                &mut p_bid,
                &frame.primary,
                &cfg.primary_leg,
            ),
            (
                PairLeg::Primary,
                &mut p_ask,
                &frame.primary,
                &cfg.primary_leg,
            ),
            (PairLeg::Hedge, &mut h_bid, &frame.hedge, &cfg.hedge_leg),
            (PairLeg::Hedge, &mut h_ask, &frame.hedge, &cfg.hedge_leg),
        ] {
            let mut slot_events = SlotEvents::default();
            // Always pass live updated sim.net_qty() after each prior leg fill inside the frame (P0-1).
            let live_net = sim.net_qty();
            let dep = match leg {
                PairLeg::Primary => &mut primary_dep,
                PairLeg::Hedge => &mut hedge_dep,
            };
            let fill = step_slot_with_depletion(
                frame.now_ms,
                slot_opt,
                book,
                spec,
                cfg.spec.max_book_age_ms,
                live_net,
                &mut slot_events,
                Some(dep),
            );
            sim.alo_rejected_crossing += slot_events.alo_rejected_crossing;
            sim.alo_rejected_stale_book += slot_events.alo_rejected_stale_book;
            sim.cancel_in_flight_toxic_fills += slot_events.cancel_in_flight_toxic_fills;
            if let Some(fill) = fill {
                sim.apply_leg_fill(
                    leg,
                    fill.is_buy,
                    fill.qty,
                    fill.px,
                    spec.maker_fee_bps,
                    FillKind::PassiveMaker,
                );
                ctrl.record_fill(fill.is_buy, fill.px, frame.now_ms);
            }
        }

        let eq_now = sim.mark_to_market_equity(p_mid, h_mid);
        sim.update_excursion(eq_pre_fill, eq_now)?;

        let exposure = build_projected_exposure(&sim, &p_bid, &p_ask, &h_bid, &h_ask);
        let in_drain = frame.now_ms >= cfg.drain_start_ms;
        let defense = if in_drain {
            DefenseState::ReduceOnly
        } else {
            frame.defense_state
        };

        let decision = ctrl.evaluate(InternalizeTickInput {
            now_ms: frame.now_ms,
            primary_source_ms: frame.primary.source_ms,
            hedge_source_ms: frame.hedge.source_ms,
            primary_bid: frame.primary.bid_px.to_f64().unwrap_or(0.0),
            primary_ask: frame.primary.ask_px.to_f64().unwrap_or(0.0),
            hedge_bid: frame.hedge.bid_px.to_f64().unwrap_or(0.0),
            hedge_ask: frame.hedge.ask_px.to_f64().unwrap_or(0.0),
            fast_mid: frame.fast_mid,
            mlofi_signed: frame.mlofi_signed,
            pair_equity_usd: eq_now,
            defense_state: defense,
            growth_guard: cfg.growth_guard,
            exposure,
            resting_primary_bid: p_bid.as_ref().map(|o| o.limit_px),
            resting_primary_ask: p_ask.as_ref().map(|o| o.limit_px),
            resting_hedge_bid: h_bid.as_ref().map(|o| o.limit_px),
            resting_hedge_ask: h_ask.as_ref().map(|o| o.limit_px),
        });

        match decision {
            InternalizeDecision::FailClosedHalt(_) => {
                cancel_if_present(&mut p_bid, frame.now_ms, cfg.primary_leg.cancel_delay_ms);
                cancel_if_present(&mut p_ask, frame.now_ms, cfg.primary_leg.cancel_delay_ms);
                cancel_if_present(&mut h_bid, frame.now_ms, cfg.hedge_leg.cancel_delay_ms);
                cancel_if_present(&mut h_ask, frame.now_ms, cfg.hedge_leg.cancel_delay_ms);
            }
            InternalizeDecision::Zone2ProtectedIoc {
                leg,
                is_buy,
                qty,
                limit_px,
                reason,
                ..
            } => {
                // Cancel ALL active passive slots and mark same-direction
                // cancelling orders reduce_only so late cancel-in-flight fills never double-hedge or flip.
                for (slot_leg, slot_opt, delay) in [
                    (
                        PairLeg::Primary,
                        &mut p_bid,
                        cfg.primary_leg.cancel_delay_ms,
                    ),
                    (
                        PairLeg::Primary,
                        &mut p_ask,
                        cfg.primary_leg.cancel_delay_ms,
                    ),
                    (PairLeg::Hedge, &mut h_bid, cfg.hedge_leg.cancel_delay_ms),
                    (PairLeg::Hedge, &mut h_ask, cfg.hedge_leg.cancel_delay_ms),
                ] {
                    if let Some(ord) = *slot_opt {
                        if ord.cancel_requested_ms.is_none() {
                            let _ = record_venue_tx(
                                slot_leg,
                                OrderIntentClass::Cancel,
                                frame.now_ms,
                                &mut lighter_budget,
                                &mut hip3_req_window,
                                cfg.hip3_growth_req_cap_per_min,
                                &mut sim,
                            )?;
                            cancel_if_present(slot_opt, frame.now_ms, delay);
                        }
                        if let Some(o) = slot_opt.as_mut()
                            && o.is_buy == is_buy
                        {
                            o.reduce_only = true;
                        }
                    }
                }

                let leg_spec = match leg {
                    PairLeg::Primary => &cfg.primary_leg,
                    PairLeg::Hedge => &cfg.hedge_leg,
                };
                if leg == PairLeg::Hedge {
                    sim.lighter_tx_count += 1;
                    let _ = lighter_budget.try_admit_and_record_tx(
                        frame.now_ms,
                        OrderIntentClass::ReduceOnlyExit,
                        LighterTxType::CreateOrder,
                        1,
                    )?;
                } else {
                    record_hip3_request(
                        &mut hip3_req_window,
                        frame.now_ms,
                        cfg.hip3_growth_req_cap_per_min,
                        false,
                        &mut sim.rate_limit_blocked_entries,
                        &mut sim.hip3_quota_overflows,
                    );
                }
                let leg_book = match leg {
                    PairLeg::Primary => &frame.primary,
                    PairLeg::Hedge => &frame.hedge,
                };
                let avail_depth = available_ioc_depth(leg_book, is_buy, limit_px);
                let q_step = floor_qty(
                    qty.min(sim.net_qty().abs()).min(avail_depth),
                    leg_spec.lot_step_qty,
                );
                if q_step > SIM_QTY_EPS {
                    sim.apply_leg_fill(
                        leg,
                        is_buy,
                        q_step,
                        limit_px,
                        leg_spec.taker_fee_bps,
                        FillKind::Zone2Ioc,
                    );
                    sim.zone2_ioc_escapes += 1;
                    if matches!(reason, Zone2EscapeReason::MaxHoldTimeout) {
                        sim.zone2_timeout_escapes += 1;
                    }
                    ctrl.record_fill(is_buy, limit_px, frame.now_ms);
                }
            }
            InternalizeDecision::Zone1Passive {
                primary_bid,
                primary_ask,
                hedge_bid,
                hedge_ask,
                ..
            } => {
                let clip_qty_p = floor_qty(
                    cfg.spec.clip_notional_usd / p_mid,
                    cfg.primary_leg.lot_step_qty,
                );
                let clip_qty_h = floor_qty(
                    cfg.spec.clip_notional_usd / h_mid,
                    cfg.hedge_leg.lot_step_qty,
                );
                let hedge_reduce_qty = floor_qty(sim.net_qty().abs(), cfg.hedge_leg.lot_step_qty);
                let hedge_bid_qty = if matches!(
                    hedge_bid,
                    QuoteDirective::ReplaceOrPlace {
                        reduce_only: true,
                        ..
                    }
                ) {
                    hedge_reduce_qty
                } else {
                    clip_qty_h
                };
                let hedge_ask_qty = if matches!(
                    hedge_ask,
                    QuoteDirective::ReplaceOrPlace {
                        reduce_only: true,
                        ..
                    }
                ) {
                    hedge_reduce_qty
                } else {
                    clip_qty_h
                };
                for (leg, is_buy, directive, qty, slot_opt, spec, book) in [
                    (
                        PairLeg::Primary,
                        true,
                        primary_bid,
                        clip_qty_p,
                        &mut p_bid,
                        &cfg.primary_leg,
                        &frame.primary,
                    ),
                    (
                        PairLeg::Primary,
                        false,
                        primary_ask,
                        clip_qty_p,
                        &mut p_ask,
                        &cfg.primary_leg,
                        &frame.primary,
                    ),
                    (
                        PairLeg::Hedge,
                        true,
                        hedge_bid,
                        hedge_bid_qty,
                        &mut h_bid,
                        &cfg.hedge_leg,
                        &frame.hedge,
                    ),
                    (
                        PairLeg::Hedge,
                        false,
                        hedge_ask,
                        hedge_ask_qty,
                        &mut h_ask,
                        &cfg.hedge_leg,
                        &frame.hedge,
                    ),
                ] {
                    apply_directive(
                        leg,
                        is_buy,
                        directive,
                        qty,
                        frame.now_ms,
                        slot_opt,
                        spec,
                        book,
                        &mut lighter_budget,
                        &mut hip3_req_window,
                        cfg.hip3_growth_req_cap_per_min,
                        &mut sim,
                    )?;
                }
            }
        }
        sim.frames_processed += 1;
    }

    let mut mtm_net_cash = sim.realized_pnl_usd - sim.fees_usd;
    let mut terminal_drain_verified = true;
    if let Some(last) = frames.last() {
        for (leg, inv_qty, book, spec) in [
            (
                PairLeg::Primary,
                sim.inv_primary,
                &last.primary,
                &cfg.primary_leg,
            ),
            (PairLeg::Hedge, sim.inv_hedge, &last.hedge, &cfg.hedge_leg),
        ] {
            if inv_qty.abs() > SIM_QTY_EPS {
                let is_buy = inv_qty < 0.0;
                let px = if is_buy {
                    book.ask_px.to_f64().unwrap_or(0.0)
                } else {
                    book.bid_px.to_f64().unwrap_or(0.0)
                };
                if px.is_finite() && px > 0.0 {
                    let avail = available_ioc_depth(book, is_buy, px);
                    let q_close = floor_qty(inv_qty.abs().min(avail), spec.lot_step_qty);
                    if q_close > SIM_QTY_EPS {
                        sim.apply_leg_fill(
                            leg,
                            is_buy,
                            q_close,
                            px,
                            spec.taker_fee_bps,
                            FillKind::TerminalIoc,
                        );
                    }
                }
            }
        }
        let terminal_unfilled = sim.inv_primary.abs() + sim.inv_hedge.abs();
        terminal_drain_verified = terminal_unfilled <= SIM_QTY_EPS;
        let eq_end = sim.mark_to_market_equity(mid_f64(&last.primary), mid_f64(&last.hedge));
        mtm_net_cash = eq_end - cfg.initial_capital_usd;
        if terminal_drain_verified {
            sim.force_close_cycle(eq_end)?;
        }
    }

    let terminal_unfilled_qty = sim.inv_primary.abs() + sim.inv_hedge.abs();
    let net_cash = sim.realized_pnl_usd - sim.fees_usd;
    let be_bps = if sim.traded_notional_usd > SIM_QTY_EPS {
        (net_cash / sim.traded_notional_usd) * 1e4
    } else {
        0.0
    };
    Ok(PassiveSimReport {
        frames_processed: sim.frames_processed,
        passive_primary_fills: sim.passive_primary_fills,
        passive_hedge_fills: sim.passive_hedge_fills,
        zone2_ioc_escapes: sim.zone2_ioc_escapes,
        zone2_ioc_fills: sim.zone2_ioc_fills,
        terminal_ioc_fills: sim.terminal_ioc_fills,
        zone2_timeout_escapes: sim.zone2_timeout_escapes,
        alo_rejected_crossing: sim.alo_rejected_crossing,
        alo_rejected_stale_book: sim.alo_rejected_stale_book,
        cancel_in_flight_toxic_fills: sim.cancel_in_flight_toxic_fills,
        cancels_suppressed_by_gate: sim.cancels_suppressed_by_gate,
        rate_limit_blocked_entries: sim.rate_limit_blocked_entries,
        hip3_quota_overflows: sim.hip3_quota_overflows,
        lighter_tx_count: sim.lighter_tx_count,
        lighter_quota_overflows: sim.lighter_quota_overflows,
        quota_feasible: sim.hip3_quota_overflows == 0 && sim.lighter_quota_overflows == 0,
        realized_pnl_usd: sim.realized_pnl_usd,
        fees_usd: sim.fees_usd,
        net_cash_usd: net_cash,
        mark_to_market_net_cash_usd: mtm_net_cash,
        traded_notional_usd: sim.traded_notional_usd,
        breakeven_bps: be_bps,
        max_drawdown_usd: sim.max_drawdown_usd,
        unhedged_end_qty: sim.net_qty().abs(),
        primary_end_qty: sim.inv_primary,
        hedge_end_qty: sim.inv_hedge,
        terminal_unfilled_qty,
        terminal_drain_verified,
        excursion: sim.excursion,
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_directive(
    leg: PairLeg,
    is_buy: bool,
    directive: QuoteDirective,
    qty: f64,
    now_ms: u64,
    slot_opt: &mut Option<SimRestingOrder>,
    spec: &SimLegSpec,
    book: &NormalizedLegBook,
    lighter_budget: &mut LighterStandardBudget,
    hip3_window: &mut VecDeque<u64>,
    hip3_cap: u32,
    sim: &mut SimAccounting,
) -> Result<()> {
    match directive {
        QuoteDirective::Keep { .. } => {
            if slot_opt.is_some() {
                sim.cancels_suppressed_by_gate += 1;
            }
        }
        QuoteDirective::Cancel => {
            if slot_opt.is_some() {
                record_venue_tx(
                    leg,
                    OrderIntentClass::Cancel,
                    now_ms,
                    lighter_budget,
                    hip3_window,
                    hip3_cap,
                    sim,
                )?;
                cancel_if_present(slot_opt, now_ms, spec.cancel_delay_ms);
            }
        }
        QuoteDirective::ReplaceOrPlace { price, reduce_only } => {
            if let Some(existing) = *slot_opt {
                if (existing.limit_px - price).abs() > 1e-12
                    && existing.cancel_requested_ms.is_none()
                {
                    record_venue_tx(
                        leg,
                        OrderIntentClass::Cancel,
                        now_ms,
                        lighter_budget,
                        hip3_window,
                        hip3_cap,
                        sim,
                    )?;
                    cancel_if_present(slot_opt, now_ms, spec.cancel_delay_ms);
                }
                return Ok(());
            }
            let intent = if reduce_only {
                OrderIntentClass::ReduceOnlyExit
            } else {
                OrderIntentClass::RiskIncreasingEntry
            };
            if !record_venue_tx(
                leg,
                intent,
                now_ms,
                lighter_budget,
                hip3_window,
                hip3_cap,
                sim,
            )? {
                return Ok(());
            }
            if qty > SIM_QTY_EPS {
                let mut ord = SimRestingOrder {
                    is_buy,
                    limit_px: price,
                    qty,
                    filled: 0.0,
                    reduce_only,
                    arrived_ms: now_ms.saturating_add(spec.order_delay_ms),
                    admitted: false,
                    queue_ahead: 0.0,
                    pre_arrival_source_ms: None,
                    pre_arrival_cross: false,
                    pre_arrival_queue_depth: 0.0,
                    last_watermark: None,
                    cancel_requested_ms: None,
                    cancel_effective_ms: None,
                };
                ord.sample_pre_arrival(book);
                *slot_opt = Some(ord);
            }
        }
    }
    Ok(())
}

fn record_venue_tx(
    leg: PairLeg,
    intent: OrderIntentClass,
    now_ms: u64,
    lighter_budget: &mut LighterStandardBudget,
    hip3_window: &mut VecDeque<u64>,
    hip3_cap: u32,
    sim: &mut SimAccounting,
) -> Result<bool> {
    match leg {
        PairLeg::Hedge => {
            let dec = lighter_budget.try_admit_and_record_tx(
                now_ms,
                intent,
                LighterTxType::CreateOrder,
                1,
            )?;
            if dec == BudgetDecision::Allowed {
                sim.lighter_tx_count += 1;
                Ok(true)
            } else {
                sim.rate_limit_blocked_entries += 1;
                sim.lighter_quota_overflows += 1;
                Ok(false)
            }
        }
        PairLeg::Primary => Ok(record_hip3_request(
            hip3_window,
            now_ms,
            hip3_cap,
            !intent.is_exempt(),
            &mut sim.rate_limit_blocked_entries,
            &mut sim.hip3_quota_overflows,
        )),
    }
}

fn record_hip3_request(
    window: &mut VecDeque<u64>,
    now_ms: u64,
    cap: u32,
    block_on_full: bool,
    blocked_entries: &mut u64,
    overflows: &mut u64,
) -> bool {
    while window
        .front()
        .is_some_and(|ts| now_ms.saturating_sub(*ts) >= 60_000)
    {
        window.pop_front();
    }
    if window.len() >= cap as usize {
        if block_on_full {
            *blocked_entries += 1;
            return false;
        }
        *overflows += 1;
    }
    window.push_back(now_ms);
    true
}

fn build_projected_exposure(
    sim: &SimAccounting,
    p_bid: &Option<SimRestingOrder>,
    p_ask: &Option<SimRestingOrder>,
    h_bid: &Option<SimRestingOrder>,
    h_ask: &Option<SimRestingOrder>,
) -> ProjectedExposureTracker {
    ProjectedExposureTracker {
        net_primary_qty: sim.inv_primary,
        net_hedge_qty: sim.inv_hedge,
        in_flight_primary_buy: p_bid.as_ref().map_or(0.0, SimRestingOrder::remaining),
        in_flight_primary_sell: p_ask.as_ref().map_or(0.0, SimRestingOrder::remaining),
        in_flight_hedge_buy: h_bid.as_ref().map_or(0.0, SimRestingOrder::remaining),
        in_flight_hedge_sell: h_ask.as_ref().map_or(0.0, SimRestingOrder::remaining),
    }
}

pub(crate) struct SimAccounting {
    pub(crate) initial_capital_usd: f64,
    pub(crate) inv_primary: f64,
    pub(crate) avg_cost_primary: f64,
    pub(crate) inv_hedge: f64,
    pub(crate) avg_cost_hedge: f64,
    pub(crate) realized_pnl_usd: f64,
    pub(crate) fees_usd: f64,
    pub(crate) traded_notional_usd: f64,
    pub(crate) peak_equity_usd: f64,
    pub(crate) max_drawdown_usd: f64,
    active_cycle: ActiveCycleExcursion,
    pub(crate) excursion: CycleExcursionSummary,
    pub(crate) frames_processed: u64,
    pub(crate) passive_primary_fills: u64,
    pub(crate) passive_hedge_fills: u64,
    pub(crate) zone2_ioc_escapes: u64,
    pub(crate) zone2_ioc_fills: u64,
    pub(crate) terminal_ioc_fills: u64,
    pub(crate) zone2_timeout_escapes: u64,
    pub(crate) alo_rejected_crossing: u64,
    pub(crate) alo_rejected_stale_book: u64,
    pub(crate) cancel_in_flight_toxic_fills: u64,
    pub(crate) cancels_suppressed_by_gate: u64,
    pub(crate) rate_limit_blocked_entries: u64,
    pub(crate) hip3_quota_overflows: u64,
    pub(crate) lighter_tx_count: u64,
    pub(crate) lighter_quota_overflows: u64,
}

impl SimAccounting {
    pub(crate) fn new(initial_capital_usd: f64) -> Self {
        Self {
            initial_capital_usd,
            inv_primary: 0.0,
            avg_cost_primary: 0.0,
            inv_hedge: 0.0,
            avg_cost_hedge: 0.0,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            traded_notional_usd: 0.0,
            peak_equity_usd: initial_capital_usd,
            max_drawdown_usd: 0.0,
            active_cycle: ActiveCycleExcursion::default(),
            excursion: CycleExcursionSummary::default(),
            frames_processed: 0,
            passive_primary_fills: 0,
            passive_hedge_fills: 0,
            zone2_ioc_escapes: 0,
            zone2_ioc_fills: 0,
            terminal_ioc_fills: 0,
            zone2_timeout_escapes: 0,
            alo_rejected_crossing: 0,
            alo_rejected_stale_book: 0,
            cancel_in_flight_toxic_fills: 0,
            cancels_suppressed_by_gate: 0,
            rate_limit_blocked_entries: 0,
            hip3_quota_overflows: 0,
            lighter_tx_count: 0,
            lighter_quota_overflows: 0,
        }
    }

    fn net_qty(&self) -> f64 {
        self.inv_primary + self.inv_hedge
    }

    pub(crate) fn apply_leg_fill(
        &mut self,
        leg: PairLeg,
        is_buy: bool,
        qty: f64,
        px: f64,
        fee_bps: f64,
        kind: FillKind,
    ) {
        let signed = if is_buy { qty } else { -qty };
        let notional = qty * px;
        self.traded_notional_usd += notional;
        self.fees_usd += notional * fee_bps / 1e4;
        let (inv, avg_cost, passive_counter) = match leg {
            PairLeg::Primary => (
                &mut self.inv_primary,
                &mut self.avg_cost_primary,
                &mut self.passive_primary_fills,
            ),
            PairLeg::Hedge => (
                &mut self.inv_hedge,
                &mut self.avg_cost_hedge,
                &mut self.passive_hedge_fills,
            ),
        };
        match kind {
            FillKind::PassiveMaker => *passive_counter += 1,
            FillKind::Zone2Ioc => self.zone2_ioc_fills += 1,
            FillKind::TerminalIoc => self.terminal_ioc_fills += 1,
        }

        if (*inv).abs() <= SIM_QTY_EPS || (*inv).signum() == signed.signum() {
            let new_abs = inv.abs() + qty;
            *avg_cost = ((*inv).abs() * *avg_cost + qty * px) / new_abs;
            *inv += signed;
        } else {
            let close_qty = qty.min(inv.abs());
            let pnl = if *inv > 0.0 {
                (px - *avg_cost) * close_qty
            } else {
                (*avg_cost - px) * close_qty
            };
            self.realized_pnl_usd += pnl;
            let rem = qty - close_qty;
            if rem > SIM_QTY_EPS {
                *inv = if is_buy { rem } else { -rem };
                *avg_cost = px;
            } else {
                *inv += signed;
                if inv.abs() <= SIM_QTY_EPS {
                    *inv = 0.0;
                    *avg_cost = 0.0;
                }
            }
        }
    }

    pub(crate) fn mark_to_market_equity(&self, p_mid: f64, h_mid: f64) -> f64 {
        let upnl_p = if self.inv_primary.abs() > SIM_QTY_EPS {
            (p_mid - self.avg_cost_primary) * self.inv_primary
        } else {
            0.0
        };
        let upnl_h = if self.inv_hedge.abs() > SIM_QTY_EPS {
            (h_mid - self.avg_cost_hedge) * self.inv_hedge
        } else {
            0.0
        };
        self.initial_capital_usd + self.realized_pnl_usd - self.fees_usd + upnl_p + upnl_h
    }

    pub(crate) fn update_excursion(&mut self, eq_pre_fill: f64, eq_now: f64) -> Result<()> {
        self.peak_equity_usd = self.peak_equity_usd.max(eq_now);
        self.max_drawdown_usd = self.max_drawdown_usd.max(self.peak_equity_usd - eq_now);
        let has_inv = self.inv_primary.abs() > SIM_QTY_EPS || self.inv_hedge.abs() > SIM_QTY_EPS;
        if !self.active_cycle.active && has_inv {
            self.active_cycle = ActiveCycleExcursion {
                active: true,
                baseline_equity_usd: eq_pre_fill,
                peak_pnl_usd: (eq_now - eq_pre_fill).max(0.0),
                trough_pnl_usd: (eq_now - eq_pre_fill).min(0.0),
            };
        } else if self.active_cycle.active {
            let rel = eq_now - self.active_cycle.baseline_equity_usd;
            self.active_cycle.peak_pnl_usd = self.active_cycle.peak_pnl_usd.max(rel);
            self.active_cycle.trough_pnl_usd = self.active_cycle.trough_pnl_usd.min(rel);
            if !has_inv {
                self.excursion.record_cycle(
                    self.active_cycle.peak_pnl_usd,
                    self.active_cycle.trough_pnl_usd,
                    rel,
                )?;
                self.active_cycle.active = false;
            }
        }
        Ok(())
    }

    pub(crate) fn force_close_cycle(&mut self, eq_end: f64) -> Result<()> {
        if self.active_cycle.active {
            let rel = eq_end - self.active_cycle.baseline_equity_usd;
            self.excursion.record_cycle(
                self.active_cycle.peak_pnl_usd.max(rel),
                self.active_cycle.trough_pnl_usd.min(rel),
                rel,
            )?;
            self.active_cycle.active = false;
        }
        Ok(())
    }
}
