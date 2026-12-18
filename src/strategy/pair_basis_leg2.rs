//! Cap-compliant balanced order slicing and wire-price quantization for paired Leg-2 hedges and
//! orphan unwinds in [`super::PairBasisCoordinator`].

use super::{PairBasisCoordinator, metrics};
use crate::runtime::venue_port::{LegRole, OrderTimeInForce, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::PairStepOutcome;
use crate::strategy::pair_basis::ids::OrderPurpose;
use anyhow::Result;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

pub(super) const MAX_CAP_COMPLIANT_SLICES: usize = 16;

fn min_partial_slice_steps(
    step_size: Decimal,
    min_order_size: Decimal,
    min_order_notional_usd: f64,
    exec_px_usd: Decimal,
) -> u128 {
    let size_steps = if min_order_size > Decimal::ZERO {
        let mut s = (min_order_size / step_size)
            .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
            .to_u128()
            .unwrap_or(1)
            .max(1);
        if Decimal::from(s)
            .checked_mul(step_size)
            .is_some_and(|q| q < min_order_size)
        {
            s = s.saturating_add(1);
        }
        s
    } else {
        1
    };
    let notional_steps = Decimal::from_f64_retain(min_order_notional_usd)
        .filter(|n| *n > Decimal::ZERO)
        .and_then(|min_ntl| {
            let step_ntl = exec_px_usd
                .checked_mul(step_size)
                .filter(|v| *v > Decimal::ZERO)?;
            let mut s = (min_ntl / step_ntl)
                .round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
                .to_u128()
                .unwrap_or(1)
                .max(1);
            if Decimal::from(s)
                .checked_mul(step_ntl)
                .is_some_and(|ntl| ntl < min_ntl)
            {
                s = s.saturating_add(1);
            }
            Some(s)
        })
        .unwrap_or(1);
    size_steps.max(notional_steps).max(1)
}

/// Compute step-aligned order slices covering `total_qty` such that every slice obeys
/// `slice_qty * unit_px_usd <= max_order_usd`. Keeps balanced slicing when every balanced slice
/// satisfies partial-order venue minimums (`min_order_size` and `min_order_notional_usd` at
/// `exec_px_usd`); otherwise packs leading partial slices at `max_slice` so all non-final slices
/// satisfy partial-order minimums and isolates any sub-minimum remainder into the final slice.
#[allow(clippy::too_many_arguments)]
pub(super) fn plan_cap_compliant_slices(
    total_qty: Decimal,
    unit_px_usd: Decimal,
    exec_px_usd: Decimal,
    step_size: Decimal,
    min_order_size: Decimal,
    min_order_notional_usd: f64,
    max_order_usd: f64,
) -> Result<Vec<Decimal>, &'static str> {
    if total_qty <= Decimal::ZERO || unit_px_usd <= Decimal::ZERO || step_size <= Decimal::ZERO {
        return Err("invalid_cap_slice_inputs");
    }
    let Some(cap) = Decimal::from_f64_retain(max_order_usd).filter(|c| *c > Decimal::ZERO) else {
        return Err("invalid_max_order_usd");
    };
    if total_qty
        .checked_mul(unit_px_usd)
        .is_some_and(|notional| notional <= cap)
    {
        return Ok(vec![total_qty]);
    }
    let mut max_slice =
        quantize_step_qty(cap / unit_px_usd, step_size).map_err(|_| "invalid_cap_slice_step")?;
    while max_slice > Decimal::ZERO
        && max_slice
            .checked_mul(unit_px_usd)
            .is_none_or(|notional| notional > cap)
    {
        max_slice = (max_slice - step_size).max(Decimal::ZERO);
    }
    if max_slice <= Decimal::ZERO {
        return Err("single_step_exceeds_max_order_usd");
    }
    let total_steps = (total_qty / step_size)
        .round_dp_with_strategy(0, RoundingStrategy::ToZero)
        .to_u128()
        .unwrap_or(0);
    let max_steps = (max_slice / step_size)
        .round_dp_with_strategy(0, RoundingStrategy::ToZero)
        .to_u128()
        .unwrap_or(0);
    if total_steps == 0 || max_steps == 0 {
        return Err("single_step_exceeds_max_order_usd");
    }
    let needed = total_steps.div_ceil(max_steps);
    let n_slices = usize::try_from(needed)
        .unwrap_or(MAX_CAP_COMPLIANT_SLICES)
        .clamp(2, MAX_CAP_COMPLIANT_SLICES);
    let cover_steps = total_steps.min(max_steps.saturating_mul(n_slices as u128));
    let n_slices = n_slices
        .min(usize::try_from(cover_steps).unwrap_or(n_slices))
        .max(1);
    let min_partial_steps = min_partial_slice_steps(
        step_size,
        min_order_size,
        min_order_notional_usd,
        exec_px_usd,
    );
    let base = cover_steps / (n_slices as u128);
    let mut slices = Vec::with_capacity(n_slices);
    if base >= min_partial_steps {
        let rem = cover_steps % (n_slices as u128);
        for idx in 0..n_slices {
            let steps = base + u128::from((idx as u128) < rem);
            if steps > 0 {
                slices.push((Decimal::from(steps) * step_size).normalize());
            }
        }
    } else {
        let mut rem = cover_steps;
        while rem > 0 {
            let steps = rem.min(max_steps);
            slices.push((Decimal::from(steps) * step_size).normalize());
            rem -= steps;
        }
    }
    if slices.is_empty() {
        return Err("single_step_exceeds_max_order_usd");
    }
    Ok(slices)
}

pub(super) enum CappedDispatchOutcome {
    Done {
        filled: Decimal,
        avg_px: Option<Decimal>,
        post_ms: u64,
    },
    HaltedUncertain {
        client_order_id: String,
        reason: String,
        filled: Decimal,
        post_ms: u64,
    },
    HaltedRisk {
        reason: String,
        filled: Decimal,
        post_ms: u64,
    },
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(super) fn quantize_leg_limit_price(
        &self,
        leg: LegRole,
        raw_px: Decimal,
        is_buy: bool,
    ) -> Decimal {
        let quantized = match leg {
            LegRole::Primary => self.primary.quantize_limit_price(raw_px, is_buy),
            LegRole::Hedge => self.hedge.quantize_limit_price(raw_px, is_buy),
        };
        quantized.unwrap_or(raw_px)
    }

    /// Dispatch a Leg-2 hedge or orphan-unwind quantity across one or more `max_order_usd`-compliant
    /// IOC slices using the leg's quantized wire price and partial-order venue minimums.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_cap_compliant_slices(
        &mut self,
        leg: LegRole,
        purpose: OrderPurpose,
        is_buy: bool,
        total_qty: Decimal,
        raw_limit_px: Decimal,
        touch_px: Decimal,
        reduce_only: bool,
        primary_price_scale: Decimal,
        initial_dispatch_ms: u64,
        sample_now: &impl Fn() -> u64,
        uncertain_fallback_reason: &'static str,
    ) -> std::result::Result<CappedDispatchOutcome, (anyhow::Error, Decimal, u64)> {
        let (step_size, min_order_size, min_order_notional_usd) = match leg {
            LegRole::Primary => (
                self.cfg.primary.step_size,
                self.cfg.primary.min_order_size,
                self.cfg.primary.min_order_notional_usd,
            ),
            LegRole::Hedge => (
                self.cfg.hedge.step_size,
                self.cfg.hedge.min_order_size,
                self.cfg.hedge.min_order_notional_usd,
            ),
        };
        let wire_px = self.quantize_leg_limit_price(leg, raw_limit_px, is_buy);
        let check_px_native = wire_px.max(raw_limit_px);
        let exec_px_native = if touch_px > Decimal::ZERO {
            touch_px.min(wire_px).min(raw_limit_px)
        } else {
            wire_px.min(raw_limit_px)
        };
        let scale = if leg == LegRole::Primary && primary_price_scale > Decimal::ZERO {
            primary_price_scale
        } else {
            Decimal::ONE
        };
        let check_px_usd = check_px_native * scale;
        let exec_px_usd = exec_px_native * scale;
        let slices = match plan_cap_compliant_slices(
            total_qty,
            check_px_usd,
            exec_px_usd,
            step_size,
            min_order_size,
            min_order_notional_usd,
            self.cfg.max_order_usd,
        ) {
            Ok(s) => s,
            Err(reason) => {
                return Ok(CappedDispatchOutcome::HaltedRisk {
                    reason: format!("{}:{reason}", leg.as_str()),
                    filled: Decimal::ZERO,
                    post_ms: initial_dispatch_ms,
                });
            }
        };
        let mut acc_filled = Decimal::ZERO;
        let mut acc_avg_px = None;
        let mut last_ms = initial_dispatch_ms;
        for (idx, slice_qty) in slices.into_iter().enumerate() {
            let slice_dispatch_ms = if idx == 0 {
                initial_dispatch_ms
            } else {
                sample_now().max(last_ms)
            };
            let res = self
                .dispatch_leg(
                    leg,
                    purpose,
                    is_buy,
                    slice_qty,
                    wire_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    slice_dispatch_ms,
                    None,
                )
                .await;
            let post_ms = sample_now().max(slice_dispatch_ms);
            last_ms = post_ms;
            let fill = match res {
                Ok(r) => r,
                Err(err) => return Err((err, acc_filled, post_ms)),
            };
            if fill.status == VenueOrderStatus::UncertainTimeout {
                return Ok(CappedDispatchOutcome::HaltedUncertain {
                    client_order_id: fill.client_order_id,
                    reason: fill
                        .reason
                        .unwrap_or_else(|| uncertain_fallback_reason.to_owned()),
                    filled: acc_filled,
                    post_ms,
                });
            }
            if fill.filled_qty > Decimal::ZERO {
                acc_avg_px = metrics::combine_fill_vwap(
                    acc_filled,
                    acc_avg_px,
                    fill.filled_qty,
                    fill.avg_fill_price,
                );
                acc_filled += fill.filled_qty;
            }
            if fill.filled_qty < slice_qty {
                break;
            }
        }
        Ok(CappedDispatchOutcome::Done {
            filled: acc_filled,
            avg_px: acc_avg_px,
            post_ms: last_ms,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_single_reduce(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        traded_book: &NormalizedLegBook,
        traded_order: metrics::LegQuoteOrder,
        other_receipt_ms: Option<u64>,
        now_ms: u64,
        decision_now: &impl Fn() -> u64,
    ) -> Result<PairStepOutcome> {
        if self.cfg.dry_run {
            self.clear_in_flight_no_fill(now_ms);
            return Ok(PairStepOutcome::ShadowSignal {
                action_kind: match leg {
                    LegRole::Primary => "emergency_reduce_primary",
                    LegRole::Hedge => "emergency_reduce_hedge",
                },
                raw_edge_bp: None,
                req_edge_bp: None,
                qty: Some(qty),
            });
        }
        let exec_started = std::time::Instant::now();
        let sample_now = || {
            let elapsed = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            decision_now().max(now_ms.saturating_add(elapsed))
        };
        let wire_px = self.quantize_leg_limit_price(leg, limit_price, is_buy);
        let dispatch_res = self
            .dispatch_leg(
                leg,
                OrderPurpose::Exit,
                is_buy,
                qty,
                wire_px,
                OrderTimeInForce::Ioc,
                true,
                now_ms,
                None,
            )
            .await;
        let post_fill_ms = sample_now();
        let res = match dispatch_res {
            Ok(res) => res,
            Err(err) => {
                self.clear_in_flight_no_fill(post_fill_ms);
                if self.journal.is_some() {
                    self.halted = true;
                    self.metrics.uncertain_halts += 1;
                }
                return Err(err);
            }
        };
        if res.status == VenueOrderStatus::UncertainTimeout {
            self.clear_in_flight_no_fill(post_fill_ms);
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: res.client_order_id,
                leg,
                reason: res.reason.unwrap_or_else(|| "uncertain_timeout".to_owned()),
            });
        }
        let delta = if is_buy {
            res.filled_qty
        } else {
            -res.filled_qty
        };
        let (p_inv, h_inv) = match leg {
            LegRole::Primary => (self.core.inv_primary() + delta, self.core.inv_hedge()),
            LegRole::Hedge => (self.core.inv_primary(), self.core.inv_hedge() + delta),
        };
        let other_rx = other_receipt_ms.map_or(0, |rx| metrics::bounded_receipt_ms(rx, now_ms));
        let traded_rx = metrics::bounded_receipt_ms(traded_book.receipt_ms, now_ms);
        let (mut p_rx, mut h_rx) = match leg {
            LegRole::Primary => (traded_rx, other_rx),
            LegRole::Hedge => (other_rx, traded_rx),
        };
        if res.filled_qty > Decimal::ZERO {
            self.book_order.record_traded_book(
                leg,
                traded_book,
                traded_order,
                now_ms,
                &mut p_rx,
                &mut h_rx,
            );
            self.book_order.constrain_hedge_valuation_from_fill(
                self.core.config(),
                leg,
                traded_book,
                traded_order,
                now_ms,
                post_fill_ms,
                res.avg_fill_price,
            );
        }
        let p_rx = p_rx.max(self.book_order.primary_quote.max_receipt_ms);
        let h_rx = h_rx.max(self.book_order.hedge_quote.max_receipt_ms);
        self.core
            .reconcile_positions(p_inv, h_inv, p_rx, h_rx, post_fill_ms);
        Ok(PairStepOutcome::SingleLegReduced {
            leg,
            filled: res.filled_qty,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn cap_slices_pack_leading_partials_above_venue_minimums_and_isolate_final_full_close() {
        // Carbon P1-2 Counterexample A: Arcus min_order_size=1.0, step=0.1, total=1.3, px=15.42, cap=20.0.
        // Balanced [0.7, 0.6] would reject Slice 0 (< 1.0); packed [1.2, 0.1] passes partial + full-close.
        let s_a = plan_cap_compliant_slices(
            d("1.3"),
            d("15.42"),
            d("15.38"),
            d("0.1"),
            d("1.0"),
            5.0,
            20.0,
        )
        .unwrap();
        assert_eq!(s_a, vec![d("1.2"), d("0.1")]);

        // Carbon P1-2 Counterexample B: TradeXyz min_notional=10.0, step=0.01, total=0.15, px=101.0, cap=15.0.
        // Balanced [0.08, 0.07] ($8.08 < $10) would reject Slice 0; packed [0.14, 0.01] ($14.14 + $1.01 full-close) passes.
        let s_b = plan_cap_compliant_slices(
            d("0.15"),
            d("101.00"),
            d("100.75"),
            d("0.01"),
            d("0.01"),
            10.0,
            15.0,
        )
        .unwrap();
        assert_eq!(s_b, vec![d("0.14"), d("0.01")]);

        // When balanced slices satisfy partial minimums, keep balanced split.
        let s_bal = plan_cap_compliant_slices(
            d("0.199"),
            d("105.26"),
            d("105.00"),
            d("0.001"),
            d("0.001"),
            10.0,
            20.0,
        )
        .unwrap();
        assert_eq!(s_bal, vec![d("0.100"), d("0.099")]);

        // 3-slice packing isolates remainder to the final slice when base < min_partial_steps.
        let s_3 = plan_cap_compliant_slices(
            d("2.5"),
            d("16.00"),
            d("16.00"),
            d("0.1"),
            d("1.0"),
            5.0,
            20.0,
        )
        .unwrap();
        assert_eq!(s_3, vec![d("1.2"), d("1.2"), d("0.1")]);

        // Single step exceeding cap still fails closed.
        assert_eq!(
            plan_cap_compliant_slices(
                d("0.1"),
                d("250.00"),
                d("250.00"),
                d("0.1"),
                d("0.1"),
                5.0,
                20.0,
            ),
            Err("single_step_exceeds_max_order_usd")
        );
    }

    #[tokio::test]
    async fn leg2_repricing_end_to_end_packs_min_compliant_partial_and_full_close_slices() {
        use crate::daily_loss::utc_day_from_ms;
        use crate::runtime::venue_port::adapters::SimVenuePort;
        use crate::runtime::venue_port::{
            VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
        };
        use crate::strategy::pair_basis::{FxQuote, PairBasisConfig};
        use aleph_domain::VirtualClock;
        use async_trait::async_trait;

        // Wrapper enforcing real venue partial-order minimums while honoring full-close reduce_only exemptions.
        #[derive(Clone)]
        struct MinEnforcingPort {
            sim: SimVenuePort,
            full_close_min_size_exempt: bool,
        }
        #[async_trait]
        impl VenuePort for MinEnforcingPort {
            fn spec(&self) -> &VenueMarketSpec {
                self.sim.spec()
            }
            async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
                self.sim.fetch_book(t).await
            }
            async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
                self.sim.fetch_account(t).await
            }
            async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
                let pos = self.sim.position();
                let is_full_close = req.reduce_only && req.qty == pos.abs();
                let spec = self.sim.spec();
                if (!is_full_close || !self.full_close_min_size_exempt)
                    && req.qty < spec.min_order_size
                {
                    return Ok(VenueOrderResult {
                        client_order_id: req.client_order_id.clone(),
                        exchange_order_id: None,
                        status: VenueOrderStatus::Rejected,
                        filled_qty: Decimal::ZERO,
                        avg_fill_price: None,
                        reason: Some("below_min_order_size".to_owned()),
                    });
                }
                let ntl = (req.qty * req.limit_price).to_f64().unwrap_or(0.0);
                if !is_full_close && ntl < spec.min_order_notional_usd {
                    return Ok(VenueOrderResult {
                        client_order_id: req.client_order_id.clone(),
                        exchange_order_id: None,
                        status: VenueOrderStatus::Rejected,
                        filled_qty: Decimal::ZERO,
                        avg_fill_price: None,
                        reason: Some("below_min_notional".to_owned()),
                    });
                }
                self.sim.submit_order(req).await
            }
            async fn cancel_all(&self) -> Result<usize> {
                self.sim.cancel_all().await
            }
        }

        let t0 = 1_797_200_000_000_u64;
        let mk_book = |ts: u64, bid: &str, ask: &str| {
            NormalizedLegBook::from_l1(ts, ts, d(bid), d("100"), d(ask), d("100")).unwrap()
        };
        let mk_spec = |venue: VenueKind, market: &str, step: &str, min_sz: &str, min_ntl: f64| {
            VenueMarketSpec {
                venue,
                market: market.to_owned(),
                asset_class: "equity".to_owned(),
                tier: "default".to_owned(),
                settlement_currency: None,
                maker_fee_bps: 0.0,
                taker_fee_bps: 1.0,
                maker_delay_ms: 0,
                taker_delay_ms: 0,
                step_size: d(step),
                min_order_size: d(min_sz),
                min_order_notional_usd: min_ntl,
                shm_exchange_id: None,
                shm_symbol_id: None,
            }
        };
        let mk_cfg =
            |p: VenueMarketSpec, h: VenueMarketSpec, first: LegRole, cap: f64| PairBasisConfig {
                pair_id: format!("slice_{}_{}", p.venue, h.venue),
                primary: p,
                hedge: h,
                entry_bp: 10.0,
                exit_bp: 0.0,
                max_entry_bp: 80.0,
                persist_ms: 0,
                post_trade_refresh_lock: true,
                clip_usd: cap,
                max_notional_usd: 80.0,
                max_order_usd: cap,
                max_total_notional_usd: 80.0,
                max_hold_ms: 3_600_000,
                max_book_age_ms: 5_000,
                max_venue_clock_skew_ms: 5_000,
                slippage_bps: 8.0,
                orphan_unwind_slippage_bps: 25.0,
                daily_loss_limit_pct: 0.05,
                first_leg_override: Some(first),
                dual_taker_required: true,
                cross_stablecoin_max_depeg_bps: 30.0,
                cross_stablecoin_max_fx_age_ms: 60_000,
                dry_run: false,
                shm_bbo_path: None,
                shm_depth_path: None,
                leg1_edge_bounded_min_net_bps: None,
                passive_exit_wait_ms: 0,
                passive_exit_improve_inside_spread: false,
                passive_exit_cancel_edge_floor_bps: 0.5,
                passive_exit_ioc_bypass_edge_bp: None,
                orphan_unwind_cooldown_ms: 0,
                exit_taper_start_ms: None,
                exit_taper_floor_bp: None,
                timeout_exit_min_edge_bp: None,
                spread_cost_entry_coeff: 0.0,
                toxicity_guard: Default::default(),
            };

        // End-to-end Carbon P1-2 Counterexample A: Arcus Leg-2 buys 1.3 at surged $15.42 under cap=$20.
        let p_spec = mk_spec(VenueKind::Arcus, "S-USD", "0.1", "1.0", 5.0);
        let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:S", "0.1", "0.1", 10.0);
        let p_sim = SimVenuePort::new(p_spec.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(h_spec.clone(), 500.0).unwrap();
        p_sim.set_position(d("-1.3"));
        h_sim.set_position(d("1.3"));
        let mut c_a = PairBasisCoordinator::new(
            mk_cfg(p_spec, h_spec, LegRole::Hedge, 20.0),
            MinEnforcingPort {
                sim: p_sim.clone(),
                full_close_min_size_exempt: true,
            },
            MinEnforcingPort {
                sim: h_sim.clone(),
                full_close_min_size_exempt: false,
            },
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c_a.reconcile_from_venues(t0 + 200).await.unwrap();
        p_sim.set_book(mk_book(t0 + 400, "14.98", "15.00"));
        h_sim.set_book(mk_book(t0 + 400, "15.05", "15.07"));
        let surge_a = mk_book(t0 + 450, "15.36", "15.38");
        let out_a = c_a
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    p_sim.set_book(surge_a.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out_a,
            PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual.is_zero()
        ));
        let p_reqs = p_sim.submitted_orders();
        assert_eq!(
            p_reqs.iter().map(|r| r.qty).collect::<Vec<_>>(),
            vec![d("1.2"), d("0.1")]
        );
        assert!(p_sim.position().is_zero() && h_sim.position().is_zero());

        // End-to-end Carbon P1-2 Counterexample B: TradeXyz Leg-2 buys 0.15 at surged $101 under cap=$15.
        let p_spec2 = mk_spec(VenueKind::Arcus, "S2-USD", "0.01", "0.01", 5.0);
        let h_spec2 = mk_spec(VenueKind::TradeXyz, "xyz:S2", "0.01", "0.01", 10.0);
        let p_sim2 = SimVenuePort::new(p_spec2.clone(), 500.0).unwrap();
        let h_sim2 = SimVenuePort::new(h_spec2.clone(), 500.0).unwrap();
        p_sim2.set_position(d("0.15"));
        h_sim2.set_position(d("-0.15"));
        let mut c_b = PairBasisCoordinator::new(
            mk_cfg(p_spec2, h_spec2, LegRole::Primary, 15.0),
            MinEnforcingPort {
                sim: p_sim2.clone(),
                full_close_min_size_exempt: true,
            },
            MinEnforcingPort {
                sim: h_sim2.clone(),
                full_close_min_size_exempt: false,
            },
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c_b.reconcile_from_venues(t0 + 200).await.unwrap();
        p_sim2.set_book(mk_book(t0 + 400, "99.50", "99.52"));
        h_sim2.set_book(mk_book(t0 + 400, "99.38", "99.40"));
        let surge_b = mk_book(t0 + 450, "100.73", "100.75");
        let out_b = c_b
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    h_sim2.set_book(surge_b.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out_b,
            PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual.is_zero()
        ));
        let h_reqs = h_sim2.submitted_orders();
        assert_eq!(
            h_reqs.iter().map(|r| r.qty).collect::<Vec<_>>(),
            vec![d("0.14"), d("0.01")]
        );
        assert!(p_sim2.position().is_zero() && h_sim2.position().is_zero());
    }
}
