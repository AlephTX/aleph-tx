//! End-to-end paired exit, repricing surge, entry unwind, FX, and pre-Leg-1 feasibility tests.

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::exchanges::hyperliquid::PerpAsset;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig};
use aleph_domain::VirtualClock;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ts, ts, d(bid), d("100"), d(ask), d("100")).unwrap()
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
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

/// Wrapper enforcing real venue partial-order minimums while honoring full-close `reduce_only`
/// exemptions, optional Hyperliquid `PerpAsset` price ticks, and order trace recording.
#[derive(Clone)]
struct MinEnforcingPort {
    sim: SimVenuePort,
    full_close_min_size_exempt: bool,
    hl_sz_decimals: Option<u32>,
    fixed_tick: Option<Decimal>,
    trace: Arc<Mutex<Vec<String>>>,
    illegal_rejects: Arc<Mutex<Vec<String>>>,
}

impl MinEnforcingPort {
    fn new(sim: SimVenuePort, full_close_min_size_exempt: bool) -> Self {
        Self {
            sim,
            full_close_min_size_exempt,
            hl_sz_decimals: None,
            fixed_tick: None,
            trace: Arc::new(Mutex::new(Vec::new())),
            illegal_rejects: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_hl_ticks(mut self, sz_decimals: u32) -> Self {
        self.hl_sz_decimals = Some(sz_decimals);
        self
    }

    fn with_fixed_tick(mut self, tick: Decimal) -> Self {
        self.fixed_tick = Some(tick);
        self
    }

    fn trace_log(&self) -> Vec<String> {
        self.trace.lock().unwrap().clone()
    }

    fn illegal_reject_log(&self) -> Vec<String> {
        self.illegal_rejects.lock().unwrap().clone()
    }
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
    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        if let Some(tick) = self.fixed_tick {
            return Some(tick);
        }
        let sz_decimals = self.hl_sz_decimals?;
        PerpAsset {
            name: self.sim.spec().market.clone(),
            sz_decimals,
            max_leverage: 5,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        }
        .price_tick_at(price)
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let pos = self.sim.position();
        self.trace
            .lock()
            .unwrap()
            .push(format!("{}@{}", req.qty, req.limit_price));
        let reduces = req.reduce_only
            && ((req.is_buy && pos < Decimal::ZERO && req.qty <= pos.abs())
                || (!req.is_buy && pos > Decimal::ZERO && req.qty <= pos));
        let is_full_close = reduces && req.qty == pos.abs();
        let spec = self.sim.spec();
        let reject = |code: &str| {
            self.illegal_rejects
                .lock()
                .unwrap()
                .push(format!("{code}:{}@{}", req.qty, req.limit_price));
            VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(code.to_owned()),
            }
        };
        if req.reduce_only && !reduces {
            return Ok(reject("reduce_only_violation"));
        }
        if (!is_full_close || !self.full_close_min_size_exempt) && req.qty < spec.min_order_size {
            return Ok(reject("below_min_order_size"));
        }
        let ntl = (req.qty * req.limit_price).to_f64().unwrap_or(0.0);
        if !is_full_close && ntl < spec.min_order_notional_usd {
            return Ok(reject("below_min_notional"));
        }
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
}

#[tokio::test]
async fn leg2_repricing_end_to_end_packs_min_compliant_partial_and_full_close_slices() {
    let t0 = 1_797_200_000_000_u64;
    // End-to-end Carbon P1-2 Counterexample A: Arcus Leg-2 buys 1.3 at surged $15.42 under cap=$20.
    let p_spec = mk_spec(VenueKind::Arcus, "S-USD", "0.1", "1.0", 5.0);
    let h_spec = mk_spec(VenueKind::TradeXyz, "xyz:S", "0.1", "0.1", 10.0);
    let p_sim = SimVenuePort::new(p_spec.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 500.0).unwrap();
    p_sim.set_position(d("-1.3"));
    h_sim.set_position(d("1.3"));
    let p_port = MinEnforcingPort::new(p_sim.clone(), true);
    let h_port = MinEnforcingPort::new(h_sim.clone(), false);
    let mut c_a = PairBasisCoordinator::new(
        mk_cfg(p_spec, h_spec, LegRole::Hedge, 20.0),
        p_port.clone(),
        h_port.clone(),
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
    assert_eq!(
        p_sim
            .submitted_orders()
            .iter()
            .map(|r| r.qty)
            .collect::<Vec<_>>(),
        vec![d("1.2"), d("0.1")]
    );
    assert!(p_port.illegal_reject_log().is_empty() && h_port.illegal_reject_log().is_empty());
    assert!(p_sim.position().is_zero() && h_sim.position().is_zero());

    // End-to-end Carbon P1-2 Counterexample B: TradeXyz Leg-2 buys 0.15 at surged $101 under cap=$15.
    let p_spec2 = mk_spec(VenueKind::Arcus, "S2-USD", "0.01", "0.01", 5.0);
    let h_spec2 = mk_spec(VenueKind::TradeXyz, "xyz:S2", "0.01", "0.01", 10.0);
    let p_sim2 = SimVenuePort::new(p_spec2.clone(), 500.0).unwrap();
    let h_sim2 = SimVenuePort::new(h_spec2.clone(), 500.0).unwrap();
    p_sim2.set_position(d("0.15"));
    h_sim2.set_position(d("-0.15"));
    let p_port2 = MinEnforcingPort::new(p_sim2.clone(), true);
    let h_port2 = MinEnforcingPort::new(h_sim2.clone(), false);
    let mut c_b = PairBasisCoordinator::new(
        mk_cfg(p_spec2, h_spec2, LegRole::Primary, 15.0),
        p_port2.clone(),
        h_port2.clone(),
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
    assert_eq!(
        h_sim2
            .submitted_orders()
            .iter()
            .map(|r| r.qty)
            .collect::<Vec<_>>(),
        vec![d("0.14"), d("0.01")]
    );
    assert!(p_port2.illegal_reject_log().is_empty() && h_port2.illegal_reject_log().is_empty());
    assert!(p_sim2.position().is_zero() && h_sim2.position().is_zero());
}

#[tokio::test]
async fn r95_p1_2_codex_20_case_partial_clip_grid_zero_illegal_orders() {
    let t = 1_797_200_000_000_u64;
    let mut cases_run = 0usize;
    for size in ["0.15", "0.30"] {
        for max_usd in [15.0, 16.0] {
            for case in [
                "flat",
                "surge",
                "partial_leg1",
                "first_ioc_partial",
                "a99750",
                "a99751",
                "a99760",
                "a99761",
            ] {
                if max_usd > 15.0 && !matches!(case, "flat" | "surge") {
                    continue;
                }
                cases_run += 1;
                let p = mk_spec(VenueKind::Arcus, "S2-USD", "0.01", "0.01", 5.0);
                let h = mk_spec(VenueKind::TradeXyz, "xyz:S2", "0.01", "0.01", 10.0);
                let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
                let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
                ps.set_position(d(size));
                hs.set_position(-d(size));
                let p_port = MinEnforcingPort::new(ps.clone(), true);
                let h_port = MinEnforcingPort::new(hs.clone(), false).with_hl_ticks(2);
                let mut c = PairBasisCoordinator::new(
                    mk_cfg(p, h, LegRole::Primary, max_usd),
                    p_port.clone(),
                    h_port.clone(),
                    1_000.0,
                    utc_day_from_ms(t),
                    None,
                )
                .unwrap();
                c.reconcile_from_venues(t + 200).await.unwrap();
                ps.set_book(mk_book(t + 400, "99.50", "99.52"));
                hs.set_book(mk_book(t + 400, "99.38", "99.40"));
                if case == "partial_leg1" {
                    ps.push_outcome(SimOrderOutcome::FillRatio(d("0.8")));
                }
                if case == "first_ioc_partial" {
                    hs.push_outcome(SimOrderOutcome::FillRatio(d("0.5")));
                }
                let b = if let Some(a) = case.strip_prefix('a') {
                    let ask = Decimal::new(a.parse::<i64>().unwrap(), 3);
                    mk_book(t + 450, &(ask - d("0.020")).to_string(), &ask.to_string())
                } else if case == "flat" {
                    mk_book(t + 450, "99.38", "99.40")
                } else {
                    mk_book(t + 450, "100.73", "100.75")
                };
                let first = c
                    .step_live(
                        &VirtualClock::new(t + 500),
                        |_, _, ts| {
                            hs.set_book(b.clone());
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();

                // Fundamental invariant across ALL 20 cases: ZERO illegal orders ever reach either venue!
                assert!(
                    p_port.illegal_reject_log().is_empty()
                        && h_port.illegal_reject_log().is_empty(),
                    "illegal order sent on size={size} cap={max_usd} case={case}: p={:?} h={:?}",
                    p_port.illegal_reject_log(),
                    h_port.illegal_reject_log()
                );
                let net = ps.position() + hs.position();
                assert_eq!(net, c.core().inv_primary() + c.core().inv_hedge());

                let infeasible_partial_surge = size == "0.30"
                    && matches!(
                        (max_usd as u32, case),
                        (15, "surge" | "first_ioc_partial" | "a99761") | (16, "surge")
                    );
                if infeasible_partial_surge {
                    assert!(
                        matches!(first, PairStepOutcome::HaltedRisk { ref reason } if reason.contains("no_feasible_cap_compliant_slice")),
                        "expected fail-closed HaltedRisk on size={size} cap={max_usd} case={case}, got {first:?}"
                    );
                    assert!(c.is_halted());
                    assert_eq!(
                        h_port.trace_log().len(),
                        1,
                        "expected single legal prefix slice on size={size} cap={max_usd} case={case}, got {:?}",
                        h_port.trace_log()
                    );
                } else {
                    assert!(
                        matches!(
                            first,
                            PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual.is_zero()
                        ),
                        "expected clean PairedExecuted on size={size} cap={max_usd} case={case}, got {first:?}"
                    );
                    assert!(
                        net.is_zero(),
                        "expected net=0 on size={size} cap={max_usd} case={case}"
                    );
                    assert!(!c.is_halted());
                    if matches!(case, "a99751" | "a99760") {
                        assert_eq!(
                            h_port.trace_log(),
                            vec!["0.15@100".to_owned()],
                            "wire-price cap must send single 0.15@100 on size={size} case={case}"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(cases_run, 20);
}

#[tokio::test]
async fn r95_p1_2_entry_partial_unwind_non_exempt_close_fx_and_pre_leg1_guard() {
    let t0 = 1_797_200_000_000_u64;

    // 1. Fresh Entry where Leg-1 (Arcus) fills 0.06 ($6 < $10 HL min): Leg-2 sends ZERO illegal
    // order, and Arcus cleanly full-close unwinds 0.06 back to 0/0 without halting.
    {
        let p = mk_spec(VenueKind::Arcus, "E1-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:E1", "0.01", "0.01", 10.0);
        let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
        let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
        ps.push_outcome(SimOrderOutcome::FillRatio(d("0.4"))); // 0.15 * 0.4 = 0.06 exact
        let p_port = MinEnforcingPort::new(ps.clone(), true);
        let h_port = MinEnforcingPort::new(hs.clone(), false);
        let mut c = PairBasisCoordinator::new(
            mk_cfg(p, h, LegRole::Primary, 15.0),
            p_port.clone(),
            h_port.clone(),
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
            PairStepOutcome::PairedExecuted { kind: "enter", orphan_unwound, residual, .. }
                if orphan_unwound == d("0.06") && residual.is_zero()
        ));
        assert!(
            h_port.trace_log().is_empty(),
            "Leg-2 must not submit illegal $6 order"
        );
        assert!(p_port.illegal_reject_log().is_empty() && h_port.illegal_reject_log().is_empty());
        assert!(ps.position().is_zero() && hs.position().is_zero() && !c.is_halted());
    }

    // 2. Scaled-in Entry where Leg-1 (TradeXyz, min_notional=$10) holds +0.20 and adds +0.06,
    // while Leg-2 (Arcus, min_notional=$10) cannot take 0.06: Unwind sees live pos=+0.26 (partial!),
    // refuses illegal 0.06 unwind, records exact +0.26/-0.20, and halts fail-closed.
    {
        let p = mk_spec(VenueKind::Arcus, "E2-USD", "0.01", "0.01", 10.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:E2", "0.01", "0.01", 10.0);
        let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
        let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
        ps.set_position(d("-0.20"));
        hs.set_position(d("0.20"));
        hs.push_outcome(SimOrderOutcome::FillRatio(d("0.4"))); // 0.15 * 0.4 = 0.06 exact
        let p_port = MinEnforcingPort::new(ps.clone(), true);
        let h_port = MinEnforcingPort::new(hs.clone(), false);
        let mut c = PairBasisCoordinator::new(
            mk_cfg(p, h, LegRole::Hedge, 15.0),
            p_port.clone(),
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.90", "99.92"));
        hs.set_book(mk_book(t0 + 400, "99.48", "99.50"));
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
            PairStepOutcome::HaltedRisk { ref reason } if reason.contains("no_feasible_cap_compliant_slice")
        ));
        assert!(p_port.trace_log().is_empty() && h_port.trace_log().len() == 1);
        assert!(p_port.illegal_reject_log().is_empty() && h_port.illegal_reject_log().is_empty());
        assert_eq!(ps.position(), d("-0.20"));
        assert_eq!(hs.position(), d("0.26"));
        assert_eq!(c.core().inv_primary(), d("-0.20"));
        assert_eq!(c.core().inv_hedge(), d("0.26"));
        assert!(c.is_halted());
    }

    // 3. Non-exempt TradeXyz full-close with min_order_size=0.5, min_notional=$10, cap=$12, qty=1.5
    // at surged $10: exact planner emits [1.0, 0.5] instead of naive [1.2, 0.3], closing to 0/0.
    {
        let p = mk_spec(VenueKind::Arcus, "NE-USD", "0.1", "0.1", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:NE", "0.1", "0.5", 10.0);
        let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
        let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
        ps.set_position(d("1.5"));
        hs.set_position(d("-1.5"));
        let p_port = MinEnforcingPort::new(ps.clone(), true);
        let h_port = MinEnforcingPort::new(hs.clone(), false).with_fixed_tick(d("0.1"));
        let mut c = PairBasisCoordinator::new(
            mk_cfg(p, h, LegRole::Primary, 12.0),
            p_port.clone(),
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "7.90", "7.92"));
        hs.set_book(mk_book(t0 + 400, "7.88", "7.90"));
        let surge = mk_book(t0 + 450, "9.96", "9.98");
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
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual.is_zero()
        ));
        assert_eq!(
            hs.submitted_orders()
                .iter()
                .map(|r| r.qty)
                .collect::<Vec<_>>(),
            vec![d("1.0"), d("0.5")]
        );
        assert!(p_port.illegal_reject_log().is_empty() && h_port.illegal_reject_log().is_empty());
        assert!(ps.position().is_zero() && hs.position().is_zero());
    }

    // 4. Pre-Leg-1 foreseeable feasibility guard: coarse tick rounds sell wire price UP past
    // max_order_usd on a partial exit where splitting violates min_notional -> holds before Leg-1
    // with ZERO orders sent on either venue.
    {
        let p = mk_spec(VenueKind::Arcus, "PRE-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:PRE", "0.01", "0.01", 11.0);
        let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
        let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
        ps.set_position(d("-0.30"));
        hs.set_position(d("0.30"));
        let p_port = MinEnforcingPort::new(ps.clone(), true);
        let h_port = MinEnforcingPort::new(hs.clone(), false).with_fixed_tick(d("50.0"));
        let mut c = PairBasisCoordinator::new(
            mk_cfg(p, h, LegRole::Primary, 14.99),
            p_port.clone(),
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "100.28", "100.30"));
        hs.set_book(mk_book(t0 + 400, "100.50", "100.52"));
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
        assert!(p_port.trace_log().is_empty() && h_port.trace_log().is_empty());
        assert!(!c.core().in_flight() && !c.is_halted());
    }

    // 5. Cross-stablecoin FX scaling (`USDG/USDC = 0.998`): Primary Leg-2 cap checked at USD wire
    // price (`wire_px * 0.998`), fitting a single 0.15 order (`0.15 * 100.15 * 0.998 = $14.992 <= $15`).
    {
        let p = mk_spec(VenueKind::Arcus, "FX-USD", "0.01", "0.01", 5.0);
        let h = mk_spec(VenueKind::TradeXyz, "xyz:FX", "0.01", "0.01", 10.0);
        let ps = SimVenuePort::new(p.clone(), 500.0).unwrap();
        let hs = SimVenuePort::new(h.clone(), 500.0).unwrap();
        ps.set_position(d("-0.30"));
        hs.set_position(d("0.30"));
        let p_port = MinEnforcingPort::new(ps.clone(), true).with_fixed_tick(d("0.05"));
        let h_port = MinEnforcingPort::new(hs.clone(), false);
        let mut c = PairBasisCoordinator::new(
            mk_cfg(p, h, LegRole::Hedge, 15.0),
            p_port.clone(),
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(t0 + 200).await.unwrap();
        ps.set_book(mk_book(t0 + 400, "99.50", "99.52"));
        hs.set_book(mk_book(t0 + 400, "99.60", "99.62"));
        let fx_surge = mk_book(t0 + 450, "99.90", "99.92");
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    ps.set_book(fx_surge.clone());
                    Some(FxQuote::new(0.998, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", residual, .. } if residual.is_zero()
        ));
        assert_eq!(p_port.trace_log(), vec!["0.15@100.15".to_owned()]);
        assert!(p_port.illegal_reject_log().is_empty() && h_port.illegal_reject_log().is_empty());
    }
}
