//! Single-venue causal `E1–E3` simulator for `Lighter RH` shielded by `Binance (6ms)`.
//!
//! Reuses `E1` FIFO queue admission (`step_slot`), `LighterStandardBudget` `40/min` quota,
//! depth-constrained IOC (`available_ioc_depth`), and zero-allocation hot-path primitives.

use crate::order_budget::{BudgetDecision, LighterStandardBudget, LighterTxType, OrderIntentClass};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::defense_fsm::{BlockedSide, DefenseState};
use crate::strategy::passive_internalize::{
    PairLeg, QuoteDirective, Zone2EscapeReason, quantize_passive, side_directive, valid_touch,
};
use crate::strategy::passive_internalize_sim::SimAccounting;
use crate::strategy::passive_internalize_sim::sim_book::{
    FillKind, PassiveSimFrame, PassiveSimReport, SIM_QTY_EPS, SimLegSpec, SimRestingOrder,
    SlotEvents, available_ioc_depth, cancel_if_present, floor_qty, mid_f64,
};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const FAST_HIST_CAP: usize = 256;
const FAST_HIST_STEP_MS: u64 = 10;
const FLAT_EPS: f64 = 1e-9;

fn default_enforce_budget() -> bool {
    true
}

/// Strategy + execution configuration for single-venue `Lighter RH` shielded market making.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SingleVenueRhConfig {
    pub shield_theta_bps: f64,
    pub shield_lookback_ms: u64,
    pub cancel_gate_bps: f64,
    pub skew_bps_per_clip: f64,
    pub clip_notional_usd: f64,
    pub q_max_usd: f64,
    pub max_hold_ms: u64,
    pub hazard_ioc_pnl_bps: f64,
    pub tick_size: f64,
    pub max_book_age_ms: u64,
    pub leg: SimLegSpec,
    #[serde(default)]
    pub taker_delay_ms: u64,
    pub initial_capital_usd: f64,
    #[serde(default = "default_enforce_budget")]
    pub enforce_lighter_budget: bool,
    pub lighter_soft_cap_per_min: u32,
    pub drain_start_ms: u64,
}

impl SingleVenueRhConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.shield_theta_bps.is_finite() && self.shield_theta_bps > 0.0,
            "shield_theta_bps must be > 0"
        );
        ensure!(
            (1..=(FAST_HIST_CAP as u64 - 1) * FAST_HIST_STEP_MS).contains(&self.shield_lookback_ms),
            "shield_lookback_ms exceeds available fast-price history or is zero"
        );
        ensure!(
            self.cancel_gate_bps.is_finite() && self.cancel_gate_bps >= 0.0,
            "cancel_gate_bps must be >= 0"
        );
        ensure!(
            self.skew_bps_per_clip.is_finite() && self.skew_bps_per_clip >= 0.0,
            "skew_bps_per_clip must be >= 0"
        );
        ensure!(
            self.clip_notional_usd.is_finite() && self.clip_notional_usd > 0.0,
            "clip_notional_usd must be > 0"
        );
        ensure!(
            self.q_max_usd.is_finite() && self.q_max_usd >= self.clip_notional_usd,
            "q_max_usd must be >= clip_notional_usd"
        );
        ensure!(self.max_hold_ms > 0, "max_hold_ms must be > 0");
        ensure!(
            self.hazard_ioc_pnl_bps.is_finite() && self.hazard_ioc_pnl_bps < 0.0,
            "hazard_ioc_pnl_bps must be < 0"
        );
        ensure!(
            self.tick_size.is_finite() && self.tick_size > 0.0,
            "tick_size must be > 0"
        );
        ensure!(self.max_book_age_ms > 0, "max_book_age_ms must be > 0");
        self.leg.validate()?;
        ensure!(
            self.initial_capital_usd.is_finite() && self.initial_capital_usd > 0.0,
            "initial_capital_usd must be > 0"
        );
        if self.enforce_lighter_budget {
            ensure!(
                (1..=LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN)
                    .contains(&self.lighter_soft_cap_per_min),
                "lighter_soft_cap_per_min out of bounds"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SingleVenueDecision {
    FailClosedHalt,
    Zone1 {
        bid: QuoteDirective,
        ask: QuoteDirective,
    },
    Zone2Ioc {
        is_buy: bool,
        qty: f64,
        limit_px: f64,
        reason: Zone2EscapeReason,
    },
}

/// Per-tick market + inventory snapshot for [`SingleVenueRhController::evaluate`].
#[derive(Debug, Clone, Copy)]
pub struct SingleVenueTickInput {
    pub now_ms: u64,
    pub book_source_ms: u64,
    pub bid: f64,
    pub ask: f64,
    pub fast_mid: f64,
    pub inv_qty: f64,
    pub avg_cost: f64,
    pub projected_abs_qty: f64,
    pub defense_state: DefenseState,
    pub resting_bid: Option<f64>,
    pub resting_ask: Option<f64>,
}

/// Zero-allocation controller for single-venue quoting shielded by a leading fast feed.
#[derive(Debug, Clone)]
pub struct SingleVenueRhController {
    cfg: SingleVenueRhConfig,
    last_eval_ms: u64,
    fast_hist: [(u64, f64); FAST_HIST_CAP],
    hist_next: usize,
    hist_len: usize,
    last_hist_push_ms: u64,
    zone1_entered_ms: Option<u64>,
    last_nonzero_sign: i8,
}

impl SingleVenueRhController {
    pub fn new(cfg: SingleVenueRhConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            last_eval_ms: 0,
            fast_hist: [(0, 0.0); FAST_HIST_CAP],
            hist_next: 0,
            hist_len: 0,
            last_hist_push_ms: 0,
            zone1_entered_ms: None,
            last_nonzero_sign: 0,
        })
    }

    pub fn evaluate(&mut self, inp: SingleVenueTickInput) -> SingleVenueDecision {
        if inp.now_ms < self.last_eval_ms || matches!(inp.defense_state, DefenseState::Halt) {
            return SingleVenueDecision::FailClosedHalt;
        }
        self.last_eval_ms = inp.now_ms;

        if !valid_touch(
            inp.bid,
            inp.ask,
            inp.book_source_ms,
            inp.now_ms,
            self.cfg.max_book_age_ms,
        ) || !inp.fast_mid.is_finite()
            || inp.fast_mid <= 0.0
        {
            return SingleVenueDecision::FailClosedHalt;
        }

        self.push_fast_mid(inp.now_ms, inp.fast_mid);
        let mid = 0.5 * (inp.bid + inp.ask);
        self.update_timer(inp.now_ms, inp.inv_qty);

        let unrealized_bps =
            if inp.inv_qty.abs() > FLAT_EPS && inp.avg_cost.is_finite() && inp.avg_cost > 0.0 {
                if inp.inv_qty > 0.0 {
                    (mid / inp.avg_cost - 1.0) * 1e4
                } else {
                    (1.0 - mid / inp.avg_cost) * 1e4
                }
            } else {
                0.0
            };

        let projected_abs_usd = inp.projected_abs_qty * mid;
        let zone2_reason = if self
            .zone1_entered_ms
            .is_some_and(|t0| inp.now_ms.saturating_sub(t0) >= self.cfg.max_hold_ms)
        {
            Some(Zone2EscapeReason::MaxHoldTimeout)
        } else if inp.inv_qty.abs() > FLAT_EPS && unrealized_bps <= self.cfg.hazard_ioc_pnl_bps {
            Some(Zone2EscapeReason::HazardPnl)
        } else if projected_abs_usd > self.cfg.q_max_usd + 1e-9 {
            Some(Zone2EscapeReason::InventoryCap)
        } else {
            None
        };

        if let Some(reason) = zone2_reason
            && inp.inv_qty.abs() > FLAT_EPS
        {
            let is_buy = inp.inv_qty < 0.0;
            let limit_px = if is_buy { inp.ask } else { inp.bid };
            return SingleVenueDecision::Zone2Ioc {
                is_buy,
                qty: inp.inv_qty.abs(),
                limit_px,
                reason,
            };
        }

        let ret_bps = self.leader_return_bps(inp.now_ms, inp.fast_mid);
        let shield_block_ask = ret_bps >= self.cfg.shield_theta_bps;
        let shield_block_bid = ret_bps <= -self.cfg.shield_theta_bps;
        let defense_allow_open = matches!(
            inp.defense_state,
            DefenseState::Normal | DefenseState::Caution | DefenseState::SideDefense { .. }
        );
        let (side_blocks_buy, side_blocks_sell) = match inp.defense_state {
            DefenseState::SideDefense { blocked_side } => (
                matches!(blocked_side, BlockedSide::Buy | BlockedSide::Both),
                matches!(blocked_side, BlockedSide::Sell | BlockedSide::Both),
            ),
            _ => (false, false),
        };
        let cap_open = projected_abs_usd >= self.cfg.q_max_usd - 1e-9;

        let reducing_buy = inp.inv_qty < -FLAT_EPS;
        let reducing_sell = inp.inv_qty > FLAT_EPS;

        let q_clips = (inp.inv_qty * mid) / self.cfg.clip_notional_usd;
        let skew_bps = self.cfg.skew_bps_per_clip * q_clips;
        let bid_target = if reducing_buy {
            inp.bid
        } else {
            inp.bid * (1.0 - skew_bps.max(0.0) / 1e4)
        };
        let ask_target = if reducing_sell {
            inp.ask
        } else {
            inp.ask * (1.0 + (-skew_bps).max(0.0) / 1e4)
        };

        let q_bid = quantize_passive(bid_target, true, self.cfg.tick_size, inp.bid, inp.ask);
        let q_ask = quantize_passive(ask_target, false, self.cfg.tick_size, inp.bid, inp.ask);

        let allow_bid = ((defense_allow_open && !side_blocks_buy && !cap_open) || reducing_buy)
            && !shield_block_bid;
        let allow_ask = ((defense_allow_open && !side_blocks_sell && !cap_open) || reducing_sell)
            && !shield_block_ask;

        SingleVenueDecision::Zone1 {
            bid: side_directive(
                q_bid,
                inp.resting_bid,
                self.cfg.cancel_gate_bps,
                reducing_buy,
                allow_bid,
            ),
            ask: side_directive(
                q_ask,
                inp.resting_ask,
                self.cfg.cancel_gate_bps,
                reducing_sell,
                allow_ask,
            ),
        }
    }

    fn push_fast_mid(&mut self, now_ms: u64, fast_mid: f64) {
        if self.hist_len == 0 || now_ms >= self.last_hist_push_ms.saturating_add(FAST_HIST_STEP_MS)
        {
            self.fast_hist[self.hist_next] = (now_ms, fast_mid);
            self.hist_next = (self.hist_next + 1) % FAST_HIST_CAP;
            self.hist_len = (self.hist_len + 1).min(FAST_HIST_CAP);
            self.last_hist_push_ms = now_ms;
        }
    }

    fn leader_return_bps(&self, now_ms: u64, fast_mid: f64) -> f64 {
        let cutoff = now_ms.saturating_sub(self.cfg.shield_lookback_ms);
        for offset in 1..=self.hist_len {
            let idx = (self.hist_next + FAST_HIST_CAP - offset) % FAST_HIST_CAP;
            let (ts, px) = self.fast_hist[idx];
            if ts <= cutoff && px > 0.0 {
                return (fast_mid / px - 1.0) * 1e4;
            }
        }
        0.0
    }

    fn update_timer(&mut self, now_ms: u64, inv_qty: f64) {
        let sign = if inv_qty > FLAT_EPS {
            1
        } else if inv_qty < -FLAT_EPS {
            -1
        } else {
            0
        };
        if sign == 0 {
            self.zone1_entered_ms = None;
            self.last_nonzero_sign = 0;
        } else if self.last_nonzero_sign != sign {
            self.zone1_entered_ms = Some(now_ms);
            self.last_nonzero_sign = sign;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingZone2Ioc {
    is_buy: bool,
    qty: f64,
    limit_px: f64,
    arrived_ms: u64,
    reason: Zone2EscapeReason,
}

struct RhExecState<'a> {
    cfg: &'a SingleVenueRhConfig,
    lighter_budget: LighterStandardBudget,
    prem_window: VecDeque<u64>,
    sim: SimAccounting,
}

impl<'a> RhExecState<'a> {
    fn new(cfg: &'a SingleVenueRhConfig) -> Result<Self> {
        let (rest_soft, tx_soft) = if cfg.enforce_lighter_budget {
            let tx_soft = cfg.lighter_soft_cap_per_min;
            let rest_soft = tx_soft
                .saturating_mul(2)
                .min(45)
                .max(tx_soft)
                .min(LighterStandardBudget::REST_HARD_CAP_PER_MIN);
            (rest_soft, tx_soft)
        } else {
            (
                LighterStandardBudget::REST_HARD_CAP_PER_MIN,
                LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN,
            )
        };
        let lighter_budget =
            LighterStandardBudget::new(rest_soft, 60_000, 3)?.with_tx_type_soft_cap(tx_soft)?;
        Ok(Self {
            cfg,
            lighter_budget,
            prem_window: VecDeque::new(),
            sim: SimAccounting::new(cfg.initial_capital_usd),
        })
    }

    fn cancel_unrequested(
        &mut self,
        now_ms: u64,
        slot_opt: &mut Option<SimRestingOrder>,
    ) -> Result<()> {
        if slot_opt.is_some_and(|ord| ord.cancel_requested_ms.is_none())
            && self.record_tx(OrderIntentClass::Cancel, now_ms)?
        {
            cancel_if_present(slot_opt, now_ms, self.cfg.leg.cancel_delay_ms);
        }
        Ok(())
    }

    fn execute_zone2_ioc(&mut self, ioc: PendingZone2Ioc, book: &NormalizedLegBook) {
        let live_red = if ioc.is_buy {
            (-self.sim.inv_primary).max(0.0)
        } else {
            self.sim.inv_primary.max(0.0)
        };
        let want = ioc.qty.min(live_red);
        if want <= SIM_QTY_EPS {
            return;
        }
        let Some(limit) = Decimal::from_f64(ioc.limit_px) else {
            return;
        };
        let avail_dec = book.visible_size_within_limit(ioc.is_buy, limit);
        let avail = avail_dec.to_f64().unwrap_or(0.0);
        let mut q_step = floor_qty(want.min(avail), self.cfg.leg.lot_step_qty);
        // `floor_qty` adds +1e-9 epsilon to recover IEEE-754 drift, which can overshoot `avail_dec`
        // when exact touch depth sits barely below a lot boundary.
        if Decimal::from_f64(q_step).is_some_and(|qty| qty > avail_dec)
            && let Some(step_dec) = Decimal::from_f64(self.cfg.leg.lot_step_qty)
            && step_dec > Decimal::ZERO
        {
            q_step = ((avail_dec / step_dec).floor() * step_dec)
                .to_f64()
                .unwrap_or(0.0);
        }
        if q_step > SIM_QTY_EPS
            && let Some(px) = Decimal::from_f64(q_step)
                .and_then(|qty| book.vwap_within_limit(ioc.is_buy, limit, qty))
                .and_then(|vwap| vwap.to_f64())
        {
            self.sim.apply_leg_fill(
                PairLeg::Primary,
                ioc.is_buy,
                q_step,
                px,
                self.cfg.leg.taker_fee_bps,
                FillKind::Zone2Ioc,
            );
            self.sim.zone2_ioc_escapes += 1;
            if matches!(ioc.reason, Zone2EscapeReason::MaxHoldTimeout) {
                self.sim.zone2_timeout_escapes += 1;
            }
        }
    }

    fn apply_directive(
        &mut self,
        is_buy: bool,
        directive: QuoteDirective,
        qty: f64,
        now_ms: u64,
        slot_opt: &mut Option<SimRestingOrder>,
        book: &NormalizedLegBook,
    ) -> Result<()> {
        match directive {
            QuoteDirective::Keep { .. } => {
                if slot_opt.is_some() {
                    self.sim.cancels_suppressed_by_gate += 1;
                }
            }
            QuoteDirective::Cancel => self.cancel_unrequested(now_ms, slot_opt)?,
            QuoteDirective::ReplaceOrPlace { price, reduce_only } => {
                if let Some(existing) = *slot_opt {
                    if (existing.limit_px - price).abs() > 1e-12 {
                        self.cancel_unrequested(now_ms, slot_opt)?;
                    }
                    return Ok(());
                }
                let intent = if reduce_only {
                    OrderIntentClass::ReduceOnlyExit
                } else {
                    OrderIntentClass::RiskIncreasingEntry
                };
                if !self.record_tx(intent, now_ms)? {
                    return Ok(());
                }
                if qty > SIM_QTY_EPS {
                    let mut ord = SimRestingOrder {
                        is_buy,
                        limit_px: price,
                        qty,
                        filled: 0.0,
                        reduce_only,
                        arrived_ms: now_ms.saturating_add(self.cfg.leg.order_delay_ms),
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

    fn record_tx(&mut self, intent: OrderIntentClass, now_ms: u64) -> Result<bool> {
        if !self.cfg.enforce_lighter_budget {
            while self
                .prem_window
                .front()
                .is_some_and(|ts| now_ms.saturating_sub(*ts) >= 60_000)
            {
                self.prem_window.pop_front();
            }
            if self.prem_window.len() >= 4_000 {
                if !intent.is_exempt() {
                    self.sim.rate_limit_blocked_entries += 1;
                    return Ok(false);
                }
                self.sim.lighter_quota_overflows += 1;
            }
            self.prem_window.push_back(now_ms);
            self.sim.lighter_tx_count += 1;
            return Ok(true);
        }
        let tx_type = if matches!(intent, OrderIntentClass::Cancel) {
            LighterTxType::CancelOrder
        } else {
            LighterTxType::CreateOrder
        };
        let dec = self
            .lighter_budget
            .try_admit_and_record_tx(now_ms, intent, tx_type, 1)?;
        if dec == BudgetDecision::Allowed {
            self.sim.lighter_tx_count += 1;
            let rest_used = self.lighter_budget.used_weight(now_ms);
            let tx_used = self.lighter_budget.used_tx_weight(now_ms, tx_type);
            if rest_used > LighterStandardBudget::REST_HARD_CAP_PER_MIN
                || tx_used > LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
            {
                self.sim.lighter_quota_overflows += 1;
            }
            Ok(true)
        } else {
            self.sim.rate_limit_blocked_entries += 1;
            Ok(false)
        }
    }
}

/// Run causal single-venue `E1–E3` simulation using `frame.primary` as `Lighter RH` and `frame.fast_mid` as `Binance`.
pub fn run_single_venue_rh_sim(
    cfg: &SingleVenueRhConfig,
    frames: &[PassiveSimFrame],
) -> Result<PassiveSimReport> {
    cfg.validate()?;
    ensure!(
        !frames.is_empty(),
        "single-venue RH sim requires at least one frame"
    );

    let mut ctrl = SingleVenueRhController::new(*cfg)?;
    let mut state = RhExecState::new(cfg)?;
    let mut bid_slot: Option<SimRestingOrder> = None;
    let mut ask_slot: Option<SimRestingOrder> = None;
    let mut primary_dep = crate::strategy::basis_replay::LegBookDepletion::with_mode(
        crate::strategy::basis_replay::BookDepletionMode::CausalDeltaPessimistic,
    );
    let mut pending_ioc: Option<PendingZone2Ioc> = None;
    let mut prev_ms = 0_u64;

    for frame in frames {
        ensure!(
            frame.now_ms > prev_ms,
            "frames must have strictly increasing now_ms"
        );
        prev_ms = frame.now_ms;
        let mid = mid_f64(&frame.primary);
        let eq_pre = state.sim.mark_to_market_equity(mid, mid);
        let _ = primary_dep.sync_book(&frame.primary);

        for slot_opt in [&mut bid_slot, &mut ask_slot] {
            let mut events = SlotEvents::default();
            let live_net = state.sim.inv_primary;
            let fill = crate::strategy::passive_internalize_sim::sim_book::step_slot_with_depletion(
                frame.now_ms,
                slot_opt,
                &frame.primary,
                &cfg.leg,
                cfg.max_book_age_ms,
                live_net,
                &mut events,
                Some(&mut primary_dep),
            );
            state.sim.alo_rejected_crossing += events.alo_rejected_crossing;
            state.sim.alo_rejected_stale_book += events.alo_rejected_stale_book;
            state.sim.cancel_in_flight_toxic_fills += events.cancel_in_flight_toxic_fills;
            if let Some(fill) = fill {
                state.sim.apply_leg_fill(
                    PairLeg::Primary,
                    fill.is_buy,
                    fill.qty,
                    fill.px,
                    cfg.leg.maker_fee_bps,
                    FillKind::PassiveMaker,
                );
            }
        }

        if let Some(ioc) = pending_ioc
            && frame.now_ms >= ioc.arrived_ms
        {
            pending_ioc = None;
            state.execute_zone2_ioc(ioc, &frame.primary);
        }

        let eq_now = state.sim.mark_to_market_equity(mid, mid);
        state.sim.update_excursion(eq_pre, eq_now)?;

        let in_flight_open = bid_slot
            .as_ref()
            .filter(|o| !o.reduce_only)
            .map_or(0.0, SimRestingOrder::remaining)
            .max(
                ask_slot
                    .as_ref()
                    .filter(|o| !o.reduce_only)
                    .map_or(0.0, SimRestingOrder::remaining),
            );
        let projected_abs_qty = state.sim.inv_primary.abs() + in_flight_open;
        let defense = if frame.now_ms >= cfg.drain_start_ms {
            DefenseState::ReduceOnly
        } else {
            frame.defense_state
        };

        let dec = ctrl.evaluate(SingleVenueTickInput {
            now_ms: frame.now_ms,
            book_source_ms: frame.primary.source_ms,
            bid: frame.primary.bid_px.to_f64().unwrap_or(0.0),
            ask: frame.primary.ask_px.to_f64().unwrap_or(0.0),
            fast_mid: frame.fast_mid,
            inv_qty: state.sim.inv_primary,
            avg_cost: state.sim.avg_cost_primary,
            projected_abs_qty,
            defense_state: defense,
            resting_bid: bid_slot.as_ref().map(|o| o.limit_px),
            resting_ask: ask_slot.as_ref().map(|o| o.limit_px),
        });

        match dec {
            SingleVenueDecision::FailClosedHalt => {
                state.cancel_unrequested(frame.now_ms, &mut bid_slot)?;
                state.cancel_unrequested(frame.now_ms, &mut ask_slot)?;
            }
            SingleVenueDecision::Zone2Ioc {
                is_buy,
                qty,
                limit_px,
                reason,
            } => {
                for slot_opt in [&mut bid_slot, &mut ask_slot] {
                    state.cancel_unrequested(frame.now_ms, slot_opt)?;
                    if let Some(o) = slot_opt.as_mut()
                        && o.is_buy == is_buy
                    {
                        o.reduce_only = true;
                    }
                }
                if pending_ioc.is_none()
                    && state.record_tx(OrderIntentClass::ReduceOnlyExit, frame.now_ms)?
                {
                    let ioc = PendingZone2Ioc {
                        is_buy,
                        qty,
                        limit_px,
                        arrived_ms: frame.now_ms.saturating_add(cfg.taker_delay_ms),
                        reason,
                    };
                    if cfg.taker_delay_ms == 0 {
                        state.execute_zone2_ioc(ioc, &frame.primary);
                    } else {
                        pending_ioc = Some(ioc);
                    }
                }
            }
            SingleVenueDecision::Zone1 { bid, ask } => {
                if pending_ioc.is_some() {
                    for (directive, slot_opt) in [(bid, &mut bid_slot), (ask, &mut ask_slot)] {
                        if matches!(directive, QuoteDirective::Cancel) {
                            state.cancel_unrequested(frame.now_ms, slot_opt)?;
                        }
                    }
                } else {
                    let open_qty = floor_qty(cfg.clip_notional_usd / mid, cfg.leg.lot_step_qty);
                    let red_qty = floor_qty(state.sim.inv_primary.abs(), cfg.leg.lot_step_qty);
                    for (is_buy, directive, slot_opt) in
                        [(true, bid, &mut bid_slot), (false, ask, &mut ask_slot)]
                    {
                        let q = if matches!(
                            directive,
                            QuoteDirective::ReplaceOrPlace {
                                reduce_only: true,
                                ..
                            }
                        ) {
                            red_qty
                        } else {
                            open_qty
                        };
                        state.apply_directive(
                            is_buy,
                            directive,
                            q,
                            frame.now_ms,
                            slot_opt,
                            &frame.primary,
                        )?;
                    }
                }
            }
        }
        state.sim.frames_processed += 1;
    }
    let mut sim = state.sim;

    let mut mtm_net_cash = sim.realized_pnl_usd - sim.fees_usd;
    let mut terminal_drain_verified = true;
    if let Some(last) = frames.last() {
        if sim.inv_primary.abs() > SIM_QTY_EPS {
            let is_buy = sim.inv_primary < 0.0;
            let px = if is_buy {
                last.primary.ask_px.to_f64().unwrap_or(0.0)
            } else {
                last.primary.bid_px.to_f64().unwrap_or(0.0)
            };
            if px.is_finite() && px > 0.0 {
                let avail = available_ioc_depth(&last.primary, is_buy, px);
                let q_close = floor_qty(sim.inv_primary.abs().min(avail), cfg.leg.lot_step_qty);
                if q_close > SIM_QTY_EPS {
                    sim.apply_leg_fill(
                        PairLeg::Primary,
                        is_buy,
                        q_close,
                        px,
                        cfg.leg.taker_fee_bps,
                        FillKind::TerminalIoc,
                    );
                }
            }
        }
        terminal_drain_verified = sim.inv_primary.abs() <= SIM_QTY_EPS;
        let last_mid = mid_f64(&last.primary);
        let eq_end = sim.mark_to_market_equity(last_mid, last_mid);
        mtm_net_cash = eq_end - cfg.initial_capital_usd;
        if terminal_drain_verified {
            sim.force_close_cycle(eq_end)?;
        }
    }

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
        quota_feasible: sim.lighter_quota_overflows == 0,
        realized_pnl_usd: sim.realized_pnl_usd,
        fees_usd: sim.fees_usd,
        net_cash_usd: net_cash,
        mark_to_market_net_cash_usd: mtm_net_cash,
        traded_notional_usd: sim.traded_notional_usd,
        breakeven_bps: be_bps,
        max_drawdown_usd: sim.max_drawdown_usd,
        unhedged_end_qty: sim.inv_primary.abs(),
        primary_end_qty: sim.inv_primary,
        hedge_end_qty: 0.0,
        terminal_unfilled_qty: sim.inv_primary.abs(),
        terminal_drain_verified,
        excursion: sim.excursion,
    })
}

#[cfg(test)]
#[path = "single_venue_rh_sim_tests.rs"]
mod tests;
