//! Regression suite for Milestone 12 Pillar 12B:
//! - Post-Leg-1 live sided-FX refresh and overflow/corrupt/expiry parity fallback in
//!   `resolve_reduce_only_leg2_repricing_with_fx`.
//! - Priority-0 checked FX unscaling (`unscale_primary_limit_checked`) eliminating panics on
//!   zero/negative scale or `Decimal` overflow while failing safely on mandatory vs optional paths.
//! - Priority-0 `execute_single_reduce` post-backfill live-FX settlement revalidation at `done_ms`
//!   (`total_est_fees_usd` / `incomplete_cash_cycles` parity with `report_paired_cash`).

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::exec::entry;
use crate::strategy::pair_basis::test_support::{dec, test_book_sz, test_cfg, test_spec};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome};
use aleph_domain::{Clock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex};

const T0: u64 = 1_798_000_000_000;

fn mk_spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some(ccy.to_owned());
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_book_sz(ts, bid, "50", ask, "50")
}

#[derive(Clone)]
struct BackfillTimedPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    submit_advance_ms: u64,
    backfill_advance_ms: u64,
    backfill_vwap: Option<Decimal>,
    strip_fill_price: bool,
}

impl BackfillTimedPort {
    fn new(sim: SimVenuePort, clock: &VirtualClock) -> Self {
        Self {
            sim,
            clock: clock.clone(),
            submit_advance_ms: 0,
            backfill_advance_ms: 0,
            backfill_vwap: None,
            strip_fill_price: false,
        }
    }
}

#[async_trait]
impl VenuePort for BackfillTimedPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now_ms).await
    }
    fn has_fast_book_feed(&self) -> bool {
        self.sim.has_fast_book_feed()
    }
    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.sim.try_read_fast_book(now_ms)
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut res = self.sim.submit_order(req).await?;
        if self.submit_advance_ms > 0 {
            self.clock.advance_ms(self.submit_advance_ms);
        }
        if self.strip_fill_price {
            res.avg_fill_price = None;
            if res.exchange_order_id.is_none() {
                res.exchange_order_id = Some("sim-p0-backfill-oid".to_owned());
            }
        }
        Ok(res)
    }
    async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> Result<()> {
        self.sim.cancel_order(cid, oid).await
    }
    async fn query_order_terminal(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.sim.query_order_terminal(cid, oid).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn resolve_order_fill_vwap(&self, _oid: &str, _qty: Decimal) -> Option<Decimal> {
        if self.backfill_advance_ms > 0 {
            self.clock.advance_ms(self.backfill_advance_ms);
        }
        self.backfill_vwap
    }
}

fn cross_ccy_cfg(p_spec: VenueMarketSpec, h_spec: VenueMarketSpec) -> PairBasisConfig {
    let mut cfg = test_cfg("m12_fx_parity", p_spec, h_spec);
    cfg.cross_stablecoin_max_fx_age_ms = 10_000;
    cfg.cross_stablecoin_max_depeg_bps = 15.0;
    cfg.primary.taker_fee_bps = 10.0;
    cfg.hedge.taker_fee_bps = 10.0;
    cfg.clip_usd = 100.0;
    cfg.max_order_usd = 200.0;
    cfg.max_notional_usd = 200.0;
    cfg.max_total_notional_usd = 400.0;
    cfg.slippage_bps = 20.0;
    cfg.orphan_unwind_slippage_bps = 25.0;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    cfg
}

fn mk_inputs(now_ms: u64, fx: Option<FxQuote>) -> entry::Inputs {
    entry::Inputs {
        now_ms,
        regime: SessionRegime::UsRth,
        fx,
    }
}

#[tokio::test]
async fn reduce_only_leg2_repricing_refreshes_live_sided_fx_and_falls_back_safely() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-FX", "USDG");
    let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-FX", "USDC");
    let cfg = cross_ccy_cfg(p_spec.clone(), h_spec.clone());
    let p_sim = SimVenuePort::new(p_spec, 500.0).expect("p_sim");
    let h_sim = SimVenuePort::new(h_spec, 500.0).expect("h_sim");
    p_sim.set_book(mk_book(T0 + 50, "99.90", "100.10"));
    h_sim.set_book(mk_book(T0 + 50, "99.95", "100.05"));
    p_sim.set_position(dec("1"));
    h_sim.set_position(dec("-1"));
    let mut coord = PairBasisCoordinator::new(
        cfg,
        p_sim.clone(),
        h_sim,
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("coord");

    let initial_fx = FxQuote::new(1.0, 1.0, T0).with_sided_bbo(1.0, 1.0, 1.0, 1.0);
    let normal_p_book = mk_book(T0 + 50, "99.90", "100.10");

    // Subcase A: genuine live depeg (0.9845 bid / 0.9855 ask) when second_leg == Primary (selling Primary).
    let depeg_fx = FxQuote::new(0.9850, 1.0, T0 + 50).with_sided_bbo(0.9845, 0.9855, 1.0, 1.0);
    let mut scale = Decimal::ONE;
    let mut dec_fx = Some(initial_fx);
    let mut sample_a = |_: &_| mk_inputs(T0 + 50, Some(depeg_fx));
    let sample_now = || T0 + 50;
    let rep_a = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            true, // buying Hedge => selling Primary (primary_is_buy = false)
            LegRole::Primary,
            false,
            T0 + 50,
            T0 + 50,
            &sample_now,
            None,
            &normal_p_book,
            dec("99.70"),
            &mut scale,
            &mut dec_fx,
            Some(&mut sample_a),
        )
        .await
        .expect("live depeg repricing");
    assert!(rep_a.repriced_px.is_some());
    assert!(
        (scale - dec("0.9845")).abs() < dec("0.000000000001"),
        "sell_primary must use primary_bid_usd, got {scale}"
    );
    assert_eq!(dec_fx.map(|q| q.primary_usd), Some(0.9850));

    // Subcase B: live FX dropout -> NEVER blocks exit, degrades cleanly to 1:1 parity & decision_fx = None.
    let mut scale_b = dec("0.9845");
    let mut dec_fx_b = Some(depeg_fx);
    let mut sample_b = |_: &_| mk_inputs(T0 + 100, None);
    let sample_now_b = || T0 + 100;
    let rep_b = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            true,
            LegRole::Primary,
            false,
            T0 + 100,
            T0 + 100,
            &sample_now_b,
            None,
            &normal_p_book,
            dec("99.70"),
            &mut scale_b,
            &mut dec_fx_b,
            Some(&mut sample_b),
        )
        .await
        .expect("dropout must not block mandatory exit");
    assert!(rep_b.repriced_px.is_some());
    assert_eq!(scale_b, Decimal::ONE);
    assert!(dec_fx_b.is_none());

    // Subcase C: corrupt > 5_000 bp print -> degrades cleanly to 1:1 parity & decision_fx = None.
    let corrupt_fx = FxQuote::new(1.90, 1.0, T0 + 150).with_sided_bbo(1.89, 1.91, 1.0, 1.0);
    let mut scale_c = dec("0.99");
    let mut dec_fx_c = Some(depeg_fx);
    let mut sample_c = |_: &_| mk_inputs(T0 + 150, Some(corrupt_fx));
    let sample_now_c = || T0 + 150;
    let rep_c = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Primary,
            true, // buying Primary
            LegRole::Hedge,
            false,
            T0 + 150,
            T0 + 150,
            &sample_now_c,
            None,
            &normal_p_book,
            dec("99.70"),
            &mut scale_c,
            &mut dec_fx_c,
            Some(&mut sample_c),
        )
        .await
        .expect("corrupt fx must not block mandatory exit");
    assert!(rep_c.repriced_px.is_some());
    assert_eq!(scale_c, Decimal::ONE);
    assert!(dec_fx_c.is_none());

    // Subcase D: Decimal scaling overflow on extreme Primary book price -> degrades cleanly to 1:1 parity.
    let extreme_bid = Decimal::MAX / dec("1.15");
    let extreme_ask = extreme_bid + Decimal::ONE;
    let extreme_book = NormalizedLegBook {
        source_ms: T0 + 200,
        receipt_ms: T0 + 200,
        bid_px: extreme_bid,
        bid_sz: dec("10"),
        ask_px: extreme_ask,
        ask_sz: dec("10"),
        bids: vec![(extreme_bid, dec("10"))],
        asks: vec![(extreme_ask, dec("10"))],
    };
    p_sim.set_book(extreme_book.clone());
    let wide_valid_fx = FxQuote::new(1.30, 1.0, T0 + 200).with_sided_bbo(1.30, 1.30, 1.0, 1.0);
    let mut scale_d = dec("0.99");
    let mut dec_fx_d = Some(depeg_fx);
    let mut sample_d = |_: &_| mk_inputs(T0 + 200, Some(wide_valid_fx));
    let sample_now_d = || T0 + 200;
    let rep_d = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            true,
            LegRole::Primary,
            false,
            T0 + 200,
            T0 + 200,
            &sample_now_d,
            None,
            &extreme_book,
            extreme_bid,
            &mut scale_d,
            &mut dec_fx_d,
            Some(&mut sample_d),
        )
        .await
        .expect("scaling overflow must not block mandatory exit");
    assert!(rep_d.repriced_px.is_some());
    assert_eq!(scale_d, Decimal::ONE);
    assert!(dec_fx_d.is_none());

    // Subcase E ([P0-1] Counterexample A): cand_book == None (live fetch error) with overflowing fallback_primary_book.
    p_sim.clear_book();
    let mut scale_e = dec("0.99");
    let mut dec_fx_e = Some(depeg_fx);
    let mut sample_e = |_: &_| mk_inputs(T0 + 250, Some(wide_valid_fx));
    let sample_now_e = || T0 + 250;
    let rep_e = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            true,
            LegRole::Primary,
            false,
            T0 + 250,
            T0 + 250,
            &sample_now_e,
            None,
            &extreme_book,
            extreme_bid,
            &mut scale_e,
            &mut dec_fx_e,
            Some(&mut sample_e),
        )
        .await
        .expect("cand_book None overflow must degrade cleanly");
    assert!(rep_e.repriced_px.is_none());
    assert_eq!(scale_e, Decimal::ONE);
    assert!(dec_fx_e.is_none());

    // Subcase F ([P0-1] Counterexample B): cand_book fits under sided=1.30, but BUY slippage repriced_px*1.30 overflows!
    let slip_ask = dec("60883790501346210196884927989");
    let slip_bid = slip_ask - Decimal::ONE;
    let slip_book = NormalizedLegBook {
        source_ms: T0 + 300,
        receipt_ms: T0 + 300,
        bid_px: slip_bid,
        bid_sz: dec("10"),
        ask_px: slip_ask,
        ask_sz: dec("10"),
        bids: vec![(slip_bid, dec("10"))],
        asks: vec![(slip_ask, dec("10"))],
    };
    p_sim.set_book(slip_book.clone());
    let mut scale_f = dec("0.99");
    let mut dec_fx_f = Some(depeg_fx);
    let mut sample_f = |_: &_| mk_inputs(T0 + 300, Some(wide_valid_fx));
    let sample_now_f = || T0 + 300;
    let rep_f = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            false, // selling Hedge => buying Primary (second_buy = true)
            LegRole::Primary,
            true,
            T0 + 300,
            T0 + 300,
            &sample_now_f,
            None,
            &slip_book,
            slip_ask,
            &mut scale_f,
            &mut dec_fx_f,
            Some(&mut sample_f),
        )
        .await
        .expect("slippage-adjusted repriced_px overflow must degrade cleanly");
    assert!(rep_f.repriced_px.is_some());
    assert_eq!(scale_f, Decimal::ONE);
    assert!(dec_fx_f.is_none());

    // Subcase G ([P1-2]): aged fallback/supervised_second (> entry max_book_age_ms) must NOT
    // clobber fresh live depegged FX when checking structural scaling safety!
    p_sim.clear_book();
    let sup_book = mk_book(T0 + 350, "99.90", "100.10");
    let sup = (
        sup_book.clone(),
        metrics::LegQuoteOrder::Fresh {
            effective_receipt_ms: T0 + 350,
        },
        T0 + 350,
    );
    let aged_dispatch_ms = T0 + 350 + 6_000; // exceeds entry max_book_age_ms = 5_000
    let fresh_depeg =
        FxQuote::new(0.9850, 1.0, aged_dispatch_ms).with_sided_bbo(0.9845, 0.9855, 1.0, 1.0);
    let mut scale_g = Decimal::ONE;
    let mut dec_fx_g = Some(initial_fx);
    let mut sample_g = |_: &_| mk_inputs(aged_dispatch_ms, Some(fresh_depeg));
    let sample_now_g = || aged_dispatch_ms;
    let rep_g = coord
        .resolve_reduce_only_leg2_repricing_with_fx(
            LegRole::Hedge,
            true,
            LegRole::Primary,
            false,
            aged_dispatch_ms,
            aged_dispatch_ms,
            &sample_now_g,
            Some(&sup),
            &sup_book,
            dec("99.70"),
            &mut scale_g,
            &mut dec_fx_g,
            Some(&mut sample_g),
        )
        .await
        .expect("aged fallback/supervised_second must keep fresh live depegged FX");
    assert!(
        !rep_g.live_admitted && !rep_g.sup_admitted,
        "stale book (> 5s) falls back to decision-time fallback_primary_book"
    );
    assert!(
        (scale_g - dec("0.9845")).abs() < dec("0.000000000001"),
        "aged fallback book must preserve live depegged FX, got {scale_g}"
    );
    assert_eq!(dec_fx_g.map(|q| q.primary_usd), Some(0.9850));
}

#[test]
fn unscale_primary_limit_checked_handles_zero_and_overflow_without_panic() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-FX", "USDG");
    let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-FX", "USDC");
    let cfg = cross_ccy_cfg(p_spec.clone(), h_spec.clone());
    let book = mk_book(T0, "99.90", "100.10");
    let p_sim = SimVenuePort::new(p_spec, 500.0).expect("p_sim");
    let h_sim = SimVenuePort::new(h_spec, 500.0).expect("h_sim");
    p_sim.set_book(book.clone());
    h_sim.set_book(book.clone());
    let coord =
        PairBasisCoordinator::new(cfg, p_sim, h_sim, 1_000.0, utc_day_from_ms(T0), None).unwrap();

    // Valid scale.
    let (px, sc) = coord
        .unscale_primary_limit_checked(&book, true, dec("100.20"), dec("1.002"), false)
        .expect("valid unscale");
    assert_eq!(px, dec("100"));
    assert_eq!(sc, dec("1.002"));

    // Zero and negative scale: optional fails closed, mandatory falls back to native protective price.
    assert_eq!(
        coord.unscale_primary_limit_checked(&book, true, dec("100.0"), Decimal::ZERO, false),
        None
    );
    assert_eq!(
        coord.unscale_primary_limit_checked(&book, false, dec("100.0"), dec("-1"), false),
        None
    );
    let (fb_px, fb_sc) = coord
        .unscale_primary_limit_checked(&book, false, dec("100.0"), Decimal::ZERO, true)
        .expect("mandatory zero-scale fallback");
    assert_eq!(fb_sc, Decimal::ONE);
    assert!(fb_px > Decimal::ZERO && fb_px <= book.bid_px);

    // Decimal division overflow (Decimal::MAX / 0.5): zero panic!
    assert_eq!(
        coord.unscale_primary_limit_checked(&book, true, Decimal::MAX, dec("0.5"), false),
        None
    );
    let (ov_px, ov_sc) = coord
        .unscale_primary_limit_checked(&book, true, Decimal::MAX, dec("0.5"), true)
        .expect("mandatory overflow fallback");
    assert_eq!(ov_sc, Decimal::ONE);
    assert!(ov_px >= book.ask_px);
}

#[tokio::test]
async fn single_reduce_priority0_revalidates_settlement_fx_after_backfill() {
    let run_case = |post_backfill_fx: Option<FxQuote>| async move {
        let clock = VirtualClock::new(T0);
        let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-FX", "USDG");
        let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-FX", "USDC");
        let cfg = cross_ccy_cfg(p_spec.clone(), h_spec.clone());
        let p_sim = SimVenuePort::new(p_spec, 500.0).expect("p_sim");
        let h_sim = SimVenuePort::new(h_spec, 500.0).expect("h_sim");
        p_sim.set_book(mk_book(T0, "100.00", "100.10"));
        h_sim.set_book(mk_book(T0, "100.00", "100.10"));
        p_sim.set_position(dec("1"));
        h_sim.set_position(Decimal::ZERO);
        p_sim.push_outcome(SimOrderOutcome::FillFull);

        let mut p_port = BackfillTimedPort::new(p_sim, &clock);
        p_port.strip_fill_price = true;
        p_port.backfill_advance_ms = 30_000; // exceeds cross_stablecoin_max_fx_age_ms = 10_000
        p_port.backfill_vwap = Some(dec("100.00"));
        let h_port = BackfillTimedPort::new(h_sim, &clock);
        let mut coord =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .expect("coord");
        // Establish confirmed single-leg residual on Primary (1.0 long, 0.0 hedge).
        coord
            .reconcile_from_venues(T0)
            .await
            .expect("reconcile residual");

        let decision_fx = FxQuote::new(1.0, 1.0, T0).with_sided_bbo(1.0, 1.0, 1.0, 1.0);
        let post_fx = Arc::new(Mutex::new(post_backfill_fx));
        let post_fx_cb = post_fx.clone();
        let out = coord
            .step_live(
                &clock,
                move |_, _, now_ms| {
                    if now_ms <= T0 {
                        Some(decision_fx)
                    } else {
                        *post_fx_cb.lock().unwrap()
                    }
                },
                |_| None,
            )
            .await
            .expect("P0 step");
        (out, coord.metrics().clone(), coord.is_halted())
    };

    // Case 1: Fresh post-backfill FX with genuine live depeg (0.90 USD per USDG).
    // Filled 1.0 @ 100.00 * 0.90 * 10 bp = $0.090 (NOT $0.100 at stale 1.0 FX).
    let (out1, m1, halted1) = run_case(Some(
        FxQuote::new(0.90, 1.0, T0 + 30_000).with_sided_bbo(0.90, 0.90, 1.0, 1.0),
    ))
    .await;
    assert!(!halted1);
    assert!(matches!(
        out1,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    assert_eq!(m1.incomplete_cash_cycles, 0);
    assert!(
        (m1.total_est_fees_usd - 0.09).abs() < 1e-9,
        "expected $0.09 fee at post-backfill 0.90 FX, got {}",
        m1.total_est_fees_usd
    );

    // Case 2: FX drops out during 30s backfill -> P0 reduction STILL succeeds, marks incomplete cash.
    let (out2, m2, halted2) = run_case(None).await;
    assert!(!halted2);
    assert!(matches!(
        out2,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    assert_eq!(m2.incomplete_cash_cycles, 1);
    assert_eq!(m2.total_est_fees_usd, 0.0);

    // Case 3: Corrupt > 5_000 bp FX print during backfill -> P0 reduction STILL succeeds, marks incomplete cash.
    let (out3, m3, halted3) = run_case(Some(
        FxQuote::new(2.0, 1.0, T0 + 30_000).with_sided_bbo(2.0, 2.0, 1.0, 1.0),
    ))
    .await;
    assert!(!halted3);
    assert!(matches!(
        out3,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    assert_eq!(m3.incomplete_cash_cycles, 1);
    assert_eq!(m3.total_est_fees_usd, 0.0);
}

#[tokio::test]
async fn single_reduce_partial_fill_before_halt_or_err_still_records_settlement_fx() {
    // [P1-3]: 2.0 primary residual across $100 max_order_usd slices -> Slice 1 fills 1.0 @ 100.00
    // taking 250 ms, then Slice 2 hits UncertainTimeout (HaltedUncertain) or SubmitError (Err).
    // Both halted partial-fill exits MUST still record the $0.09 taker fee at post-fill live FX!
    for slice2_outcome in [
        SimOrderOutcome::UncertainTimeout,
        SimOrderOutcome::SubmitError("http_503".to_owned()),
    ] {
        let is_err = matches!(slice2_outcome, SimOrderOutcome::SubmitError(_));
        let clock = VirtualClock::new(T0);
        let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-FX", "USDG");
        let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-FX", "USDC");
        let mut cfg = cross_ccy_cfg(p_spec.clone(), h_spec.clone());
        cfg.max_order_usd = 100.0;
        cfg.max_notional_usd = 300.0;
        cfg.max_total_notional_usd = 400.0;
        let p_sim = SimVenuePort::new(p_spec, 500.0).expect("p_sim");
        let h_sim = SimVenuePort::new(h_spec, 500.0).expect("h_sim");
        p_sim.set_book(mk_book(T0, "100.00", "100.10"));
        h_sim.set_book(mk_book(T0, "100.00", "100.10"));
        p_sim.set_position(dec("2"));
        h_sim.set_position(Decimal::ZERO);
        p_sim.push_outcome(SimOrderOutcome::FillFull);
        p_sim.push_outcome(slice2_outcome);

        let mut p_port = BackfillTimedPort::new(p_sim, &clock);
        p_port.submit_advance_ms = 250;
        let h_port = BackfillTimedPort::new(h_sim, &clock);
        let mut coord =
            PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
                .expect("coord");
        coord
            .reconcile_from_venues(T0)
            .await
            .expect("reconcile 2.0 residual");

        let fx_start = FxQuote::new(1.0, 1.0, T0).with_sided_bbo(1.0, 1.0, 1.0, 1.0);
        let mut live_sample = |_: &_| {
            let now_ms = clock.now_unix_ms();
            mk_inputs(
                now_ms,
                Some(FxQuote::new(0.90, 1.0, now_ms).with_sided_bbo(0.90, 0.90, 1.0, 1.0)),
            )
        };
        let book = mk_book(T0, "100.00", "100.10");
        let fx_arg = SingleReduceFx {
            primary_price_scale: Decimal::ONE,
            decision_fx: Some(fx_start),
            sample: Some(&mut live_sample),
        };
        let res = coord
            .execute_single_reduce(
                LegRole::Primary,
                false,
                dec("2"),
                dec("99.80"),
                fx_arg,
                &book,
                metrics::LegQuoteOrder::Fresh {
                    effective_receipt_ms: T0,
                },
                Some(T0),
                T0,
                &clock,
            )
            .await;
        if is_err {
            assert!(
                res.is_err(),
                "expected SubmitError propagation, got {res:?}"
            );
        } else {
            assert!(
                matches!(res, Ok(PairStepOutcome::HaltedUncertain { .. })),
                "expected HaltedUncertain on Slice 2 timeout, got {res:?}"
            );
        }
        assert!(coord.is_halted());
        assert_eq!(coord.metrics().incomplete_cash_cycles, 0);
        assert!(
            (coord.metrics().total_est_fees_usd - 0.09).abs() < 1e-9,
            "partial Slice 1 fill before halt/err (is_err={is_err}) must record $0.09 fee, got {}",
            coord.metrics().total_est_fees_usd
        );
    }
}
