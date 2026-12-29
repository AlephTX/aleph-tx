//! Configuration, report structs, `L5` excursion validation, and `E1` book helpers for `passive_internalize_sim`.

use crate::order_budget::LighterStandardBudget;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::basis_replay::LegBookDepletion;
use crate::strategy::defense_fsm::DefenseState;
use crate::strategy::passive_internalize::{HftTenDofConfig, Hip3GrowthModeGuard, MarketPairSpec};
use anyhow::{Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};

pub(crate) const SIM_QTY_EPS: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FillKind {
    PassiveMaker,
    Zone2Ioc,
    TerminalIoc,
}

/// Per-venue execution latency, fee, and lot-step specification.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SimLegSpec {
    pub order_delay_ms: u64,
    pub cancel_delay_ms: u64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    pub lot_step_qty: f64,
}

impl SimLegSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.maker_fee_bps.is_finite() && self.taker_fee_bps.is_finite(),
            "leg fees must be finite"
        );
        ensure!(
            self.taker_fee_bps >= 0.0 && self.lot_step_qty.is_finite() && self.lot_step_qty > 0.0,
            "taker_fee_bps must be >= 0 and lot_step_qty > 0"
        );
        Ok(())
    }
}

/// Complete replay configuration for two-leg Passive-Passive + Threshold-IOC evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PassiveSimConfig {
    pub strategy: HftTenDofConfig,
    pub spec: MarketPairSpec,
    pub growth_guard: Hip3GrowthModeGuard,
    pub primary_leg: SimLegSpec,
    pub hedge_leg: SimLegSpec,
    pub initial_capital_usd: f64,
    pub lighter_soft_cap_per_min: u32,
    pub hip3_growth_req_cap_per_min: u32,
    pub drain_start_ms: u64,
}

impl PassiveSimConfig {
    pub fn validate(&self) -> Result<()> {
        self.strategy.validate()?;
        self.spec.validate()?;
        self.primary_leg.validate()?;
        self.hedge_leg.validate()?;
        ensure!(
            self.initial_capital_usd.is_finite() && self.initial_capital_usd > 0.0,
            "initial_capital_usd must be > 0"
        );
        ensure!(
            (1..=LighterStandardBudget::HARD_CAP_PER_MIN).contains(&self.lighter_soft_cap_per_min),
            "lighter_soft_cap_per_min out of bounds"
        );
        ensure!(
            self.hip3_growth_req_cap_per_min > 0,
            "hip3_growth_req_cap_per_min must be > 0"
        );
        Ok(())
    }
}

/// Synchronized input frame for offline passive-passive simulation.
#[derive(Debug, Clone)]
pub struct PassiveSimFrame {
    pub now_ms: u64,
    pub primary: NormalizedLegBook,
    pub hedge: NormalizedLegBook,
    pub fast_mid: f64,
    pub mlofi_signed: f64,
    pub defense_state: DefenseState,
}

/// `L5` validated cycle excursion metrics (`MAE`, `MFE`, `EndTradeDrawdown`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CycleExcursionSummary {
    pub cycles_closed: u64,
    pub worst_mae_usd: f64,
    pub best_mfe_usd: f64,
    pub max_end_trade_drawdown_usd: f64,
}

impl CycleExcursionSummary {
    /// Validate and record one completed cycle's `MAE`, `MFE`, and `EndTradeDrawdown` fail-closed.
    pub fn record_cycle(
        &mut self,
        peak_pnl_usd: f64,
        trough_pnl_usd: f64,
        realized_usd: f64,
    ) -> Result<()> {
        ensure!(
            peak_pnl_usd.is_finite() && trough_pnl_usd.is_finite() && realized_usd.is_finite(),
            "non-finite cycle excursion PnL input"
        );
        let mae = (-trough_pnl_usd).max(0.0);
        let mfe = peak_pnl_usd.max(0.0);
        let end_dd = mfe - realized_usd;
        ensure!(
            mae.is_finite() && mfe.is_finite() && end_dd.is_finite() && mae >= 0.0 && mfe >= 0.0,
            "invalid computed excursion metrics"
        );
        self.cycles_closed += 1;
        self.worst_mae_usd = self.worst_mae_usd.max(mae);
        self.best_mfe_usd = self.best_mfe_usd.max(mfe);
        self.max_end_trade_drawdown_usd = self.max_end_trade_drawdown_usd.max(end_dd.max(0.0));
        Ok(())
    }
}

/// Summary report emitted by [`super::run_passive_internalize_sim`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PassiveSimReport {
    pub frames_processed: u64,
    pub passive_primary_fills: u64,
    pub passive_hedge_fills: u64,
    pub zone2_ioc_escapes: u64,
    pub zone2_ioc_fills: u64,
    pub terminal_ioc_fills: u64,
    pub zone2_timeout_escapes: u64,
    pub alo_rejected_crossing: u64,
    pub alo_rejected_stale_book: u64,
    pub cancel_in_flight_toxic_fills: u64,
    pub cancels_suppressed_by_gate: u64,
    pub rate_limit_blocked_entries: u64,
    pub hip3_quota_overflows: u64,
    pub lighter_tx_count: u64,
    pub lighter_quota_overflows: u64,
    pub quota_feasible: bool,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_cash_usd: f64,
    pub mark_to_market_net_cash_usd: f64,
    pub traded_notional_usd: f64,
    pub breakeven_bps: f64,
    pub max_drawdown_usd: f64,
    pub unhedged_end_qty: f64,
    pub primary_end_qty: f64,
    pub hedge_end_qty: f64,
    pub terminal_unfilled_qty: f64,
    pub terminal_drain_verified: bool,
    pub excursion: CycleExcursionSummary,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SimRestingOrder {
    pub is_buy: bool,
    pub limit_px: f64,
    pub qty: f64,
    pub filled: f64,
    pub reduce_only: bool,
    pub arrived_ms: u64,
    pub admitted: bool,
    pub queue_ahead: f64,
    pub pre_arrival_source_ms: Option<u64>,
    pub pre_arrival_cross: bool,
    pub pre_arrival_queue_depth: f64,
    pub last_watermark: Option<(u64, u64)>,
    pub cancel_requested_ms: Option<u64>,
    pub cancel_effective_ms: Option<u64>,
}

impl SimRestingOrder {
    pub fn remaining(&self) -> f64 {
        (self.qty - self.filled).max(0.0)
    }

    pub fn is_in_cancel_window(&self, source_ms: u64) -> bool {
        self.cancel_requested_ms.is_some_and(|req| {
            source_ms >= req && self.cancel_effective_ms.is_some_and(|eff| source_ms <= eff)
        })
    }

    pub fn sample_pre_arrival(&mut self, book: &NormalizedLegBook) {
        if book.source_ms <= self.arrived_ms {
            let bid = book.bid_px.to_f64().unwrap_or(0.0);
            let ask = book.ask_px.to_f64().unwrap_or(0.0);
            self.pre_arrival_cross = if self.is_buy {
                ask <= self.limit_px
            } else {
                bid >= self.limit_px
            };
            self.pre_arrival_queue_depth = same_side_touch_depth(book, self.is_buy, self.limit_px);
            self.pre_arrival_source_ms = Some(book.source_ms);
        }
    }
}

pub(crate) struct FillEvent {
    pub is_buy: bool,
    pub qty: f64,
    pub px: f64,
}

#[derive(Debug, Default)]
pub(crate) struct SlotEvents {
    pub alo_rejected_crossing: u64,
    pub alo_rejected_stale_book: u64,
    pub cancel_in_flight_toxic_fills: u64,
}

/// Advance one resting order slot with `E1` causal admission, stale-book expiry, queue depletion,
/// and optional persistent [`LegBookDepletion`] so repeated or tick-jittered crossing snapshots
/// cannot resurrect previously consumed resting liquidity.
#[allow(clippy::too_many_arguments)]
pub(crate) fn step_slot_with_depletion(
    now_ms: u64,
    slot_opt: &mut Option<SimRestingOrder>,
    book: &NormalizedLegBook,
    spec: &SimLegSpec,
    max_book_age_ms: u64,
    net_unhedged_qty: f64,
    events: &mut SlotEvents,
    mut depletion: Option<&mut LegBookDepletion>,
) -> Option<FillEvent> {
    let mut ord = (*slot_opt)?;

    // Sample all books with source_ms <= arrived_ms into persistent pre_arrival state;
    // reject StaleBook cleanly if arrival passes max_book_age_ms without a pre-arrival snapshot.
    if !ord.admitted {
        ord.sample_pre_arrival(book);
        let ready = book.source_ms >= ord.arrived_ms
            || now_ms > ord.arrived_ms.saturating_add(max_book_age_ms);
        if ready {
            let fresh_evidence = ord
                .pre_arrival_source_ms
                .is_some_and(|src| ord.arrived_ms.saturating_sub(src) <= max_book_age_ms);
            if !fresh_evidence {
                events.alo_rejected_stale_book += 1;
                *slot_opt = None;
                return None;
            }
            if ord.pre_arrival_cross {
                events.alo_rejected_crossing += 1;
                *slot_opt = None;
                return None;
            }
            ord.admitted = true;
            ord.queue_ahead = ord.pre_arrival_queue_depth;
        }
    }

    if let Some(eff_ms) = ord.cancel_effective_ms
        && book.source_ms > eff_ms
    {
        *slot_opt = None;
        return None;
    }

    let mut fill_evt = None;
    let watermark = (book.receipt_ms, book.source_ms);
    let fresh_snapshot = ord.last_watermark.is_none_or(|(prev_r, prev_s)| {
        book.source_ms > prev_s || (book.source_ms == prev_s && book.receipt_ms > prev_r)
    });
    if ord.admitted && book.source_ms > ord.arrived_ms && fresh_snapshot {
        let raw_cross = match depletion.as_deref_mut() {
            Some(dep) => strict_cross_depth_depleted_f64(book, ord.is_buy, ord.limit_px, dep),
            None => strict_cross_depth_f64(book, ord.is_buy, ord.limit_px),
        };
        let consumed = raw_cross.min(ord.queue_ahead);
        ord.queue_ahead -= consumed;
        let max_reduce = if ord.reduce_only {
            if ord.is_buy && net_unhedged_qty < -SIM_QTY_EPS {
                (-net_unhedged_qty).min(ord.remaining())
            } else if !ord.is_buy && net_unhedged_qty > SIM_QTY_EPS {
                net_unhedged_qty.min(ord.remaining())
            } else {
                0.0
            }
        } else {
            ord.remaining()
        };
        let fill_qty = floor_qty((raw_cross - consumed).min(max_reduce), spec.lot_step_qty);
        let total_used = consumed + fill_qty;
        if total_used > SIM_QTY_EPS
            && let Some(dep) = depletion
            && let Some(used_dec) = Decimal::from_f64_retain(total_used)
        {
            dep.record_fill(book, ord.is_buy, used_dec);
        }
        if consumed > 0.0 || fill_qty > SIM_QTY_EPS {
            ord.last_watermark = Some(watermark);
        }
        if fill_qty > SIM_QTY_EPS {
            if ord.is_in_cancel_window(book.source_ms) {
                events.cancel_in_flight_toxic_fills += 1;
            }
            ord.filled += fill_qty;
            fill_evt = Some(FillEvent {
                is_buy: ord.is_buy,
                qty: fill_qty,
                px: ord.limit_px,
            });
        }
    }

    if ord.remaining() <= SIM_QTY_EPS {
        *slot_opt = None;
    } else {
        *slot_opt = Some(ord);
    }
    fill_evt
}

pub(crate) fn cancel_if_present(
    slot_opt: &mut Option<SimRestingOrder>,
    now_ms: u64,
    cancel_delay_ms: u64,
) {
    if let Some(ord) = slot_opt.as_mut()
        && ord.cancel_requested_ms.is_none()
    {
        ord.cancel_requested_ms = Some(now_ms);
        ord.cancel_effective_ms = Some(now_ms.saturating_add(cancel_delay_ms));
    }
}

pub(crate) fn mid_f64(book: &NormalizedLegBook) -> f64 {
    0.5 * (book.bid_px.to_f64().unwrap_or(0.0) + book.ask_px.to_f64().unwrap_or(0.0))
}

pub(crate) fn floor_qty(raw: f64, step: f64) -> f64 {
    if !raw.is_finite() || raw <= 0.0 || step <= 0.0 {
        return 0.0;
    }
    ((raw / step) + 1e-9).floor() * step
}

fn same_side_touch_depth(book: &NormalizedLegBook, is_buy: bool, limit_px: f64) -> f64 {
    let levels = if is_buy { &book.bids } else { &book.asks };
    let mut sum = 0.0;
    for &(px, sz) in levels {
        let p = px.to_f64().unwrap_or(0.0);
        let s = sz.to_f64().unwrap_or(0.0);
        if (is_buy && p >= limit_px - 1e-12) || (!is_buy && p <= limit_px + 1e-12) {
            sum += s;
        }
    }
    if sum > 0.0 {
        return sum;
    }
    let touch_px = if is_buy {
        book.bid_px.to_f64().unwrap_or(0.0)
    } else {
        book.ask_px.to_f64().unwrap_or(0.0)
    };
    let touch_sz = if is_buy {
        book.bid_sz.to_f64().unwrap_or(0.0)
    } else {
        book.ask_sz.to_f64().unwrap_or(0.0)
    };
    if (is_buy && touch_px >= limit_px - 1e-12) || (!is_buy && touch_px <= limit_px + 1e-12) {
        touch_sz
    } else {
        0.0
    }
}

fn strict_cross_depth_f64(book: &NormalizedLegBook, is_buy: bool, limit_px: f64) -> f64 {
    let mut sum = 0.0;
    if is_buy {
        for &(px, sz) in &book.asks {
            let p = px.to_f64().unwrap_or(f64::INFINITY);
            if p < limit_px - 1e-12 {
                sum += sz.to_f64().unwrap_or(0.0);
            }
        }
        if sum == 0.0 && book.ask_px.to_f64().unwrap_or(f64::INFINITY) < limit_px - 1e-12 {
            sum = book.ask_sz.to_f64().unwrap_or(0.0);
        }
    } else {
        for &(px, sz) in &book.bids {
            let p = px.to_f64().unwrap_or(0.0);
            if p > limit_px + 1e-12 {
                sum += sz.to_f64().unwrap_or(0.0);
            }
        }
        if sum == 0.0 && book.bid_px.to_f64().unwrap_or(0.0) > limit_px + 1e-12 {
            sum = book.bid_sz.to_f64().unwrap_or(0.0);
        }
    }
    sum
}

fn strict_cross_depth_depleted_f64(
    book: &NormalizedLegBook,
    is_buy: bool,
    limit_px: f64,
    dep: &mut LegBookDepletion,
) -> f64 {
    let (rem_bids, rem_asks) = dep.sync_book(book);
    let levels = if is_buy { &rem_asks } else { &rem_bids };
    let mut sum = 0.0;
    for &(px, sz) in levels {
        let p = px
            .to_f64()
            .unwrap_or(if is_buy { f64::INFINITY } else { 0.0 });
        if (is_buy && p < limit_px - 1e-12) || (!is_buy && p > limit_px + 1e-12) {
            sum += sz.to_f64().unwrap_or(0.0);
        }
    }
    sum
}

pub(crate) fn available_ioc_depth(book: &NormalizedLegBook, is_buy: bool, limit_px: f64) -> f64 {
    let mut sum = 0.0;
    if is_buy {
        for &(px, sz) in &book.asks {
            let p = px.to_f64().unwrap_or(f64::INFINITY);
            if p <= limit_px + 1e-12 {
                sum += sz.to_f64().unwrap_or(0.0);
            }
        }
        if sum == 0.0 && book.ask_px.to_f64().unwrap_or(f64::INFINITY) <= limit_px + 1e-12 {
            sum = book.ask_sz.to_f64().unwrap_or(0.0);
        }
    } else {
        for &(px, sz) in &book.bids {
            let p = px.to_f64().unwrap_or(0.0);
            if p >= limit_px - 1e-12 {
                sum += sz.to_f64().unwrap_or(0.0);
            }
        }
        if sum == 0.0 && book.bid_px.to_f64().unwrap_or(0.0) >= limit_px - 1e-12 {
            sum = book.bid_sz.to_f64().unwrap_or(0.0);
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::basis_replay::BookDepletionMode;

    fn mk_book(source_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
        let bid_px: Decimal = bid.0.parse().unwrap();
        let bid_sz: Decimal = bid.1.parse().unwrap();
        let ask_px: Decimal = ask.0.parse().unwrap();
        let ask_sz: Decimal = ask.1.parse().unwrap();
        NormalizedLegBook {
            source_ms,
            receipt_ms: source_ms,
            bid_px,
            bid_sz,
            ask_px,
            ask_sz,
            bids: vec![(bid_px, bid_sz)],
            asks: vec![(ask_px, ask_sz)],
        }
    }

    #[test]
    fn causal_depletion_prevents_repeated_or_jittered_crossing_resurrection() {
        let spec = SimLegSpec {
            order_delay_ms: 0,
            cancel_delay_ms: 0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.1,
        };
        let mut slot = Some(SimRestingOrder {
            is_buy: true,
            limit_px: 100.0,
            qty: 2.0,
            filled: 0.0,
            reduce_only: false,
            arrived_ms: 1_000,
            admitted: true,
            queue_ahead: 0.6,
            pre_arrival_source_ms: Some(1_000),
            pre_arrival_cross: false,
            pre_arrival_queue_depth: 0.6,
            last_watermark: None,
            cancel_requested_ms: None,
            cancel_effective_ms: None,
        });
        let mut dep = LegBookDepletion::with_mode(BookDepletionMode::CausalDeltaPessimistic);
        let mut ev = SlotEvents::default();

        // Snapshot 1: ask=99.90 sz=1.0 -> consumes 0.6 queue_ahead + fills 0.4.
        let b1 = mk_book(1_010, ("99.80", "5.0"), ("99.90", "1.0"));
        let f1 = step_slot_with_depletion(
            1_010,
            &mut slot,
            &b1,
            &spec,
            500,
            0.0,
            &mut ev,
            Some(&mut dep),
        );
        assert!((f1.expect("first fill").qty - 0.4).abs() < 1e-9);

        // Snapshot 2: later timestamp, same ask=99.90 sz=1.0 -> 0 new depth, must NOT double-fill.
        let b2 = mk_book(1_020, ("99.80", "5.0"), ("99.90", "1.0"));
        assert!(
            step_slot_with_depletion(
                1_020,
                &mut slot,
                &b2,
                &spec,
                500,
                0.0,
                &mut ev,
                Some(&mut dep)
            )
            .is_none()
        );

        // Snapshot 3: tick-jitter +0.1 at same price -> only the +0.1 incremental liquidity fills.
        let b3 = mk_book(1_030, ("99.80", "5.0"), ("99.90", "1.1"));
        let f3 = step_slot_with_depletion(
            1_030,
            &mut slot,
            &b3,
            &spec,
            500,
            0.0,
            &mut ev,
            Some(&mut dep),
        );
        assert!((f3.expect("incremental fill").qty - 0.1).abs() < 1e-9);
    }
}
