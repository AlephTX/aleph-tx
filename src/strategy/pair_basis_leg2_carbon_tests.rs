//! Regression tests covering every Carbon R1 adversarial finding (`P1-1`, `P1-2`, `P1-3`, `P2-1`).

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult,
};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig};
use aleph_domain::VirtualClock;
use anyhow::bail;
use async_trait::async_trait;
use rust_decimal::prelude::ToPrimitive;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ts, ts, d(bid), d("100"), d(ask), d("100")).unwrap()
}

fn mk_book_sz(ts: u64, bid: &str, bid_sz: &str, ask: &str, ask_sz: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ts, ts, d(bid), d(bid_sz), d(ask), d(ask_sz)).unwrap()
}

fn mk_spec(
    venue: VenueKind,
    market: &str,
    step: &str,
    min_sz: &str,
    min_ntl: f64,
) -> VenueMarketSpec {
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
}

fn mk_cfg(p: VenueMarketSpec, h: VenueMarketSpec, first: LegRole, cap: f64) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: format!("carbon_{}_{}", p.venue, h.venue),
        primary: p,
        hedge: h,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: cap,
        max_notional_usd: 200.0,
        max_order_usd: cap,
        max_total_notional_usd: 200.0,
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
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

/// Strictly validates venue minimums, `max_order_usd`, optional fixed tick, and scripted errors.
#[derive(Clone)]
struct StrictCapPort {
    sim: SimVenuePort,
    exempt: bool,
    max_order_usd: f64,
    fixed_tick: Option<Decimal>,
    scripted_err: Arc<Mutex<VecDeque<bool>>>,
    violations: Arc<Mutex<Vec<String>>>,
    tifs: Arc<Mutex<Vec<OrderTimeInForce>>>,
}

impl StrictCapPort {
    fn new(sim: SimVenuePort, exempt: bool, max_order_usd: f64) -> Self {
        Self {
            sim,
            exempt,
            max_order_usd,
            fixed_tick: None,
            scripted_err: Arc::new(Mutex::new(VecDeque::new())),
            violations: Arc::new(Mutex::new(Vec::new())),
            tifs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_tick(mut self, tick: Decimal) -> Self {
        self.fixed_tick = Some(tick);
        self
    }

    fn push_submit_plan(&self, err_flags: &[bool]) {
        let mut q = self.scripted_err.lock().unwrap();
        for &f in err_flags {
            q.push_back(f);
        }
    }

    fn violations(&self) -> Vec<String> {
        self.violations.lock().unwrap().clone()
    }

    fn tifs(&self) -> Vec<OrderTimeInForce> {
        self.tifs.lock().unwrap().clone()
    }
}

#[async_trait]
impl VenuePort for StrictCapPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, t: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(t).await
    }
    async fn fetch_account(&self, t: u64) -> Result<VenueAccountState> {
        self.sim.fetch_account(t).await
    }
    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        self.fixed_tick
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.tifs.lock().unwrap().push(req.tif);
        if self.scripted_err.lock().unwrap().pop_front() == Some(true) {
            bail!("injected transport error on slice");
        }
        let pos = self.sim.position();
        let reduces = req.reduce_only
            && ((req.is_buy && pos < Decimal::ZERO && req.qty <= pos.abs())
                || (!req.is_buy && pos > Decimal::ZERO && req.qty <= pos));
        let is_full_close = reduces && req.qty == pos.abs();
        let spec = self.sim.spec();
        let ntl = (req.qty * req.limit_price)
            .to_f64()
            .unwrap_or(f64::INFINITY);
        if ntl > self.max_order_usd + 1e-9 {
            self.violations
                .lock()
                .unwrap()
                .push(format!("cap_breach:{}@{}={ntl}", req.qty, req.limit_price));
        }
        if (!is_full_close || !self.exempt) && req.qty < spec.min_order_size {
            self.violations
                .lock()
                .unwrap()
                .push(format!("min_size:{}@{}", req.qty, req.limit_price));
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("below_min_order_size".to_owned()),
            });
        }
        if !is_full_close && ntl + 1e-9 < spec.min_order_notional_usd {
            self.violations.lock().unwrap().push(format!(
                "min_notional:{}@{}={ntl}",
                req.qty, req.limit_price
            ));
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

#[tokio::test]
async fn carbon_p1_1_passive_leg1_fallback_and_static_leg2_sell_wire_guard() {
    let t0 = 1_797_200_000_000_u64;

    // Part A1: Passive PostOnly SELL would breach max_order_usd ($15.0225 > $15.00) -> falls back
    // to IOC SELL ($14.98 <= $15.00) with ZERO cap breaches.
    {
        let p = mk_spec(VenueKind::Arcus, "PA1-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:PA1", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 15.0);
        cfg.passive_exit_wait_ms = 2_000;
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("0.30"));
        hs.set_position(d("-0.30"));
        let pp = StrictCapPort::new(ps.clone(), true, 15.0);
        let hp = StrictCapPort::new(hs.clone(), false, 15.0);
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.95", "100.15"));
        hs.set_book(mk_book(t0 + 400, "99.70", "99.72"));
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", first_leg_passive: false, residual, .. }
                if residual.is_zero()
        ));
        assert_eq!(pp.tifs(), vec![OrderTimeInForce::Ioc]);
        assert!(pp.violations().is_empty() && hp.violations().is_empty());
        assert_eq!(c.metrics().passive_exit_ioc_bypasses, 1);
    }

    // Part A2: Cross-stablecoin partial passive PostOnly BUY where FX scale=1.0025 lifts USD bid
    // above $10.00 in BasisCore (100.0495 >= $10), yet native passive BUY 0.10 @ 99.80 = $9.98 < $10
    // -> falls back to IOC BUY (0.10 @ 100.13 >= $10.00) with ZERO native min-notional violations.
    {
        let p = mk_spec(VenueKind::Arcus, "PA2-USD", "0.01", "0.01", 10.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:PA2", "0.01", "0.01", 10.0);
        let mut cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 15.0);
        cfg.passive_exit_wait_ms = 2_000;
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("-0.20"));
        hs.set_position(d("0.20"));
        let pp = StrictCapPort::new(ps.clone(), true, 15.0);
        let hp = StrictCapPort::new(hs.clone(), false, 15.0);
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book_sz(t0 + 400, "99.80", "0.10", "100.05", "0.10"));
        hs.set_book(mk_book(t0 + 400, "100.40", "100.42"));
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| Some(FxQuote::new(1.0025, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", first_leg_passive: false, residual, .. }
                if residual.is_zero()
        ));
        assert_eq!(pp.tifs(), vec![OrderTimeInForce::Ioc]);
        assert!(pp.violations().is_empty() && hp.violations().is_empty());
    }

    // Part B1: Static off-tick Leg-2 SELL where protective_unwind_price quantizes to 99.75 (ok)
    // while static fallback `second_px` quantizes UP to 100.00 ($15 > $14.99 at 0.15) -> steps
    // down on `shared_step` to 0.14 ($14.00 <= $14.99, $13.965 >= $11.00) with ZERO cap breaches,
    // breaking hard time-stop deadlocks cleanly.
    {
        let p = mk_spec(VenueKind::Arcus, "PB1-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:PB1", "0.01", "0.01", 11.0);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 14.99);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("-0.30"));
        hs.set_position(d("0.30"));
        let pp = StrictCapPort::new(ps.clone(), true, 14.99);
        let hp = StrictCapPort::new(hs.clone(), false, 14.99).with_tick(d("0.25"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.48", "99.50"));
        hs.set_book(mk_book(t0 + 400, "99.90", "99.92"));
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", first_filled, second_filled, residual, .. }
                if first_filled == d("0.14") && second_filled == d("0.14") && residual.is_zero()
        ));
        assert!(pp.violations().is_empty() && hp.violations().is_empty());
        assert!(!c.is_halted() && !c.core().in_flight());
    }

    // Part B2: Same static off-tick Leg-2 SELL when `min_notional = 14.50` leaves ZERO legal
    // stepped-down quantity (0.15 * 100.00 = $15 > $14.99; 0.14 * 99.75 = $13.965 < $14.50) ->
    // still blocked BEFORE Leg-1 with ZERO orders sent on either venue.
    {
        let p = mk_spec(VenueKind::Arcus, "PB2-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:PB2", "0.01", "0.01", 14.50);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 14.99);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("-0.30"));
        hs.set_position(d("0.30"));
        let pp = StrictCapPort::new(ps.clone(), true, 14.99);
        let hp = StrictCapPort::new(hs.clone(), false, 14.99).with_tick(d("0.25"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.48", "99.50"));
        hs.set_book(mk_book(t0 + 400, "99.90", "99.92"));
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            PairStepOutcome::Hold {
                reason: "pair_order_unfeasible_under_venue_limits".to_owned(),
            }
        );
        assert!(ps.submitted_orders().is_empty() && hs.submitted_orders().is_empty());
        assert!(!c.is_halted() && !c.core().in_flight());
    }
}

#[tokio::test]
async fn carbon_p1_2_unwind_preserves_recovery_when_remaining_residual_is_legal() {
    let t0 = 1_797_200_000_000_u64;

    // Case 1: Multi-slice unwind of 0.15 on -0.30 at 101.00 (cap=$15, min_notional=$7 ->
    // max_steps=14, min_partial=7, completable as [0.08, 0.07]): when Slice 0 hits a transient IOC
    // reject, remaining 0.15 IS still completable -> MUST NOT halt and next tick closes cleanly.
    {
        let p = mk_spec(VenueKind::Arcus, "U1-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:U1", "0.01", "0.01", 7.0);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 15.0);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("0.30"));
        hs.set_position(d("-0.30"));
        hs.push_outcome(SimOrderOutcome::Reject("ioc_miss".to_owned()));
        hs.push_outcome(SimOrderOutcome::Reject("unwind_ioc_miss".to_owned()));
        let pp = StrictCapPort::new(ps.clone(), true, 15.0);
        let hp = StrictCapPort::new(hs.clone(), false, 15.0);
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.50", "99.52"));
        hs.set_book(mk_book(t0 + 400, "99.38", "99.40"));
        let surge = mk_book(t0 + 450, "100.73", "100.75");
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    hs.set_book(surge.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual == d("0.15")),
            "transient IOC miss with legal rem=0.15 must not hard-halt: {out:?}"
        );
        assert!(!c.is_halted());
        // Next tick within 200 ms SLA recovers on normalized book.
        ps.set_book(mk_book(t0 + 550, "99.50", "99.52"));
        hs.set_book(mk_book(t0 + 550, "99.38", "99.40"));
        let out2 = c
            .step_live(
                &VirtualClock::new(t0 + 550),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.15"))
        );
        assert_eq!(ps.position() + hs.position(), Decimal::ZERO);
        assert!(pp.violations().is_empty() && hp.violations().is_empty());
    }

    // Case 2: needed > MAX_CAP_COMPLIANT_SLICES (17 slices of 0.02 = 0.34 @ $100, cap=$2, min=$1).
    // 16 slices fill 0.32, leaving 0.02 ($2) legal -> MUST NOT halt; next tick closes 0.02 to 0/0.
    {
        let p = mk_spec(VenueKind::Arcus, "U17-USD", "0.01", "0.01", 1.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:U17", "0.01", "0.01", 1.0);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 2.0);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        ps.set_position(d("0.34"));
        hs.set_position(d("-0.34"));
        hs.push_outcome(SimOrderOutcome::Reject("leg2_miss".to_owned()));
        let pp = StrictCapPort::new(ps.clone(), true, 2.0);
        let hp = StrictCapPort::new(hs.clone(), false, 2.0);
        let mut c = PairBasisCoordinator::new(
            cfg,
            pp.clone(),
            hp.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "5.50", "5.52"));
        hs.set_book(mk_book(t0 + 400, "5.48", "5.50")); // 0.34 * 5.51 < $2.00 fits pre-Leg-1
        let surge17 = mk_book(t0 + 450, "99.70", "99.72"); // 99.72*1.0025=99.9693 -> max_slice=0.02 (17 slices)
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    hs.set_book(surge17.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual == d("0.02")),
            "16-slice prefix leaving legal 0.02 must not hard-halt: {out:?}"
        );
        assert!(!c.is_halted());
        ps.set_book(mk_book(t0 + 550, "5.50", "5.52"));
        hs.set_book(mk_book(t0 + 550, "99.70", "99.72"));
        let out2 = c
            .step_live(
                &VirtualClock::new(t0 + 550),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.02"))
        );
        assert!(ps.position().is_zero() && hs.position().is_zero());
        assert!(pp.violations().is_empty() && hp.violations().is_empty());
    }
}

#[tokio::test]
async fn carbon_p1_3_single_leg_reduce_enforces_wire_cap_min_notional_and_non_exempt_stepping() {
    let t0 = 1_797_200_000_000_u64;

    // Case 1: Non-exempt TradeXyz residual (-1.5, min_size=0.5, min_notional=$10, cap=$12, ask=10.00):
    // steps 1.2 -> 1.0 on tick 1 (-1.5 -> -0.5) and closes 0.5 on tick 2 (-0.5 -> 0.0), zero stub!
    {
        let p = mk_spec(VenueKind::Arcus, "SR1-USD", "0.1", "0.1", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:SR1", "0.1", "0.5", 10.0);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 12.0);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        hs.set_position(d("-1.5"));
        let pp = StrictCapPort::new(ps.clone(), true, 12.0);
        let hp = StrictCapPort::new(hs.clone(), false, 12.0).with_tick(d("0.1"));
        let mut c =
            PairBasisCoordinator::new(cfg, pp, hp.clone(), 1_000.0, utc_day_from_ms(t0), None)
                .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        hs.set_book(mk_book(t0 + 250, "9.98", "10.00"));
        let out1 = c
            .step_live(
                &VirtualClock::new(t0 + 250),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out1, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("1.0"))
        );
        assert_eq!(hs.position(), d("-0.5"));
        hs.set_book(mk_book(t0 + 260, "9.98", "10.00"));
        let out2 = c
            .step_live(
                &VirtualClock::new(t0 + 260),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out2, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("0.5"))
        );
        assert!(hs.position().is_zero() && !c.is_halted());
        assert!(hp.violations().is_empty());
    }

    // Case 2: Coarse-tick single-leg SELL (+4.00, bid=5.01, 8bp -> 5.005992, tick=0.05 -> wire=5.05,
    // cap=$20): splits 3.99 into [2.00, 1.99] ($10.10 + $10.0495 <= $20.00), ZERO cap breach.
    {
        let p = mk_spec(VenueKind::Arcus, "SR2-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:SR2", "0.01", "0.01", 5.0);
        let mut cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 20.0);
        cfg.orphan_unwind_slippage_bps = 8.0;
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        hs.set_position(d("4.00"));
        let pp = StrictCapPort::new(ps, true, 20.0);
        let hp = StrictCapPort::new(hs.clone(), false, 20.0).with_tick(d("0.05"));
        let mut c =
            PairBasisCoordinator::new(cfg, pp, hp.clone(), 1_000.0, utc_day_from_ms(t0), None)
                .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        hs.set_book(mk_book(t0 + 250, "5.01", "5.02"));
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 250),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::SingleLegReduced { leg: LegRole::Hedge, filled } if filled == d("3.99"))
        );
        assert_eq!(
            hs.submitted_orders()
                .iter()
                .map(|r| r.qty)
                .collect::<Vec<_>>(),
            vec![d("2.00"), d("1.99")]
        );
        assert!(hp.violations().is_empty());
    }

    // Case 3: Coarse-tick partial single-leg BUY (-3.00, ask=9.92, tick=0.1 -> wire=9.9, cap=10.05,
    // min_notional=$10): refuses illegal 1.01@9.9 ($9.999 < $10), sends ZERO orders, holds inside
    // 200 ms SLA, and halts past 200 ms SLA.
    {
        let p = mk_spec(VenueKind::Arcus, "SR3-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:SR3", "0.01", "0.01", 10.0);
        let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 10.05);
        let ps = SimVenuePort::new(p, 500.0).unwrap();
        let hs = SimVenuePort::new(h, 500.0).unwrap();
        hs.set_position(d("-3.00"));
        let pp = StrictCapPort::new(ps, true, 10.05);
        let hp = StrictCapPort::new(hs.clone(), false, 10.05).with_tick(d("0.1"));
        let mut c =
            PairBasisCoordinator::new(cfg, pp, hp.clone(), 1_000.0, utc_day_from_ms(t0), None)
                .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        hs.set_book(mk_book(t0 + 250, "9.90", "9.92"));
        let out_hold = c
            .step_live(
                &VirtualClock::new(t0 + 250),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out_hold, PairStepOutcome::Hold { ref reason } if reason.contains("no_feasible_cap_compliant_slice"))
        );
        assert!(hs.submitted_orders().is_empty() && !c.is_halted() && !c.core().in_flight());
        assert!(hp.violations().is_empty());

        hs.set_book(mk_book(t0 + 405, "9.90", "9.92"));
        let out_halt = c
            .step_live(
                &VirtualClock::new(t0 + 405),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out_halt, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("sla_breached"))
        );
        assert!(hs.submitted_orders().is_empty() && c.is_halted());
    }
}

#[tokio::test]
async fn carbon_p2_1_mid_loop_slice_error_records_leading_hedge_fill_valuation_and_watermark() {
    let t0 = 1_797_200_000_000_u64;
    // Multi-slice Leg-2 Hedge exit where Slice 0 fills at surged $150 (vs prior $100 mid) and
    // Slice 1 errors -> must return Err, halt, AND update hedge open_notional_usd to reflect $150!
    let p = mk_spec(VenueKind::Arcus, "P21-USD", "0.01", "0.01", 5.0);
    let h = mk_spec(VenueKind::TradeXyz, "xyz:P21", "0.01", "0.01", 10.0);
    let cfg = mk_cfg(p.clone(), h.clone(), LegRole::Primary, 20.0);
    let ps = SimVenuePort::new(p, 500.0).unwrap();
    let hs = SimVenuePort::new(h, 500.0).unwrap();
    ps.set_position(d("0.20"));
    hs.set_position(d("-0.20"));
    let pp = StrictCapPort::new(ps.clone(), true, 20.0);
    let hp = StrictCapPort::new(hs.clone(), false, 20.0);
    hp.push_submit_plan(&[false, true]); // Slice 0 fills (0.13 @ 150), Slice 1 returns Err
    let mut c =
        PairBasisCoordinator::new(cfg, pp, hp.clone(), 1_000.0, utc_day_from_ms(t0), None).unwrap();
    c.reconcile_from_venues(t0 + 200).await.unwrap();
    ps.set_book(mk_book(t0 + 400, "99.50", "99.52"));
    hs.set_book(mk_book(t0 + 400, "99.38", "99.40"));
    let surged = mk_book(t0 + 450, "149.90", "150.00");
    let res = c
        .step_live(
            &VirtualClock::new(t0 + 500),
            |_, _, ts| {
                hs.set_book(surged.clone());
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await;
    assert!(res.is_err(), "Slice 1 transport error must propagate Err");
    assert!(c.is_halted());
    // Balanced slicing splits 0.20 @ $150 under $20 cap into [0.10, 0.10]: Slice 0 fills 0.10,
    // leaving inv_hedge = -0.10; valuation must reflect $150 (~$15.0), NOT stale $99.39 (~$9.94)!
    assert_eq!(c.core().inv_hedge(), d("-0.10"));
    let notional = c.slot_valuation().open_notional_usd;
    assert!(
        notional >= 14.9,
        "Slice 0 hedge fill at $150 must update valuation on Slice 1 Err, got {notional}"
    );
    assert!(hp.violations().is_empty());

    // Same invariant on multi-slice OrderPurpose::Unwind (Leg-2 misses -> Unwind Slice 0 fills
    // at surged $150, Slice 1 errors -> valuation & watermark MUST reflect Slice 0 fill).
    {
        let p2 = mk_spec(VenueKind::Arcus, "P21U-USD", "0.01", "0.01", 5.0);
        let h2 = mk_spec(VenueKind::TradeXyz, "xyz:P21U", "0.01", "0.01", 10.0);
        let cfg2 = mk_cfg(p2.clone(), h2.clone(), LegRole::Primary, 20.0);
        let ps2 = SimVenuePort::new(p2, 500.0).unwrap();
        let hs2 = SimVenuePort::new(h2, 500.0).unwrap();
        ps2.set_position(d("0.20"));
        hs2.set_position(d("-0.20"));
        hs2.push_outcome(SimOrderOutcome::Reject("leg2_miss".to_owned()));
        let pp2 = StrictCapPort::new(ps2.clone(), true, 20.0);
        let hp2 = StrictCapPort::new(hs2.clone(), false, 20.0);
        hp2.push_submit_plan(&[false, false, true]); // Leg-2 reject, Unwind Slice 0 fill, Slice 1 Err
        let mut c2 =
            PairBasisCoordinator::new(cfg2, pp2, hp2.clone(), 1_000.0, utc_day_from_ms(t0), None)
                .unwrap();
        c2.reconcile_from_venues(t0 + 200).await.unwrap();
        ps2.set_book(mk_book(t0 + 400, "99.50", "99.52"));
        hs2.set_book(mk_book(t0 + 400, "99.38", "99.40"));
        let surged2 = mk_book(t0 + 450, "149.90", "150.00");
        let res2 = c2
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    hs2.set_book(surged2.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await;
        assert!(res2.is_err());
        assert!(c2.is_halted());
        assert_eq!(c2.core().inv_hedge(), d("-0.10"));
        assert!(
            c2.slot_valuation().open_notional_usd >= 14.9,
            "Unwind Slice 0 fill at $150 must update valuation on Slice 1 Err, got {}",
            c2.slot_valuation().open_notional_usd
        );
        assert!(hp2.violations().is_empty());
    }
}
