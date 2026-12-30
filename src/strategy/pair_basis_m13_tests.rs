//! Regression suite for Milestone 13 Pillar 13B:
//! - Persistent `max_incomplete_cash_cycles` entry-block latch (blocks entries even across
//!   reconcile sweeps, while keeping voluntary exits, timeout exits, and Priority-0 single-leg
//!   reductions 100% unblocked; `0` disables).
//! - Intra-window conservative worst-case fee/slippage/FX loss reservation into `DailyLossGuard`
//!   (`intra_window_unpriced_reserve_usd`) blocking entries before reconcile when daily loss
//!   limit would be breached, clearing cleanly ONLY on finite positive authoritative reconcile,
//!   and failing closed on `NaN`/`Inf`/overflow reserves.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{dec, fx_one, test_book_sz, test_cfg, test_spec};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome};
use aleph_domain::{Clock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;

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
struct StripVwapPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    strip_fill_price: bool,
    backfill_advance_ms: u64,
}

impl StripVwapPort {
    fn new(sim: SimVenuePort, clock: &VirtualClock) -> Self {
        Self {
            sim,
            clock: clock.clone(),
            strip_fill_price: false,
            backfill_advance_ms: 0,
        }
    }
}

#[async_trait]
impl VenuePort for StripVwapPort {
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
        if self.strip_fill_price {
            res.avg_fill_price = None;
            if res.exchange_order_id.is_none() {
                res.exchange_order_id = Some("sim-strip-oid".to_owned());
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
        None // force missing avg_px -> incomplete_cash_cycles
    }
}

fn m13_cfg(p_ccy: &str, h_ccy: &str, max_incomplete: u64, dl_pct: f64) -> PairBasisConfig {
    let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-M13", p_ccy);
    let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-M13", h_ccy);
    let mut cfg = test_cfg("m13_cash_guard", p_spec, h_spec);
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.clip_usd = 100.0;
    cfg.max_order_usd = 200.0;
    cfg.max_notional_usd = 200.0;
    cfg.max_total_notional_usd = 400.0;
    cfg.slippage_bps = 15.0;
    cfg.orphan_unwind_slippage_bps = 25.0;
    cfg.primary.taker_fee_bps = 10.0;
    cfg.hedge.taker_fee_bps = 10.0;
    cfg.daily_loss_limit_pct = dl_pct;
    cfg.max_incomplete_cash_cycles = max_incomplete;
    cfg.cross_stablecoin_max_fx_age_ms = 10_000;
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    cfg
}

#[tokio::test]
async fn incomplete_cash_cycles_latch_blocks_entries_while_preserving_exits_and_p0_reduces() {
    let clock = VirtualClock::new(T0);
    let cfg = m13_cfg("USDC", "USDC", 2, 0.25);
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    // Profitable entry book (+60 bp gross > 45 bp hurdle = 5 bp entry + 40 bp 4-leg RT fees).
    p_sim.set_book(mk_book(T0, "99.38", "99.40"));
    h_sim.set_book(mk_book(T0, "100.00", "100.02"));

    let mut p_port = StripVwapPort::new(p_sim.clone(), &clock);
    p_port.strip_fill_price = true; // forces incomplete_cash_cycles on every fill
    let h_port = StripVwapPort::new(h_sim.clone(), &clock);
    let mut coord =
        PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None).unwrap();

    // Cycle 1 (entry) -> incomplete_cash_cycles = 1 (< 2).
    let out1 = coord.step_live(&clock, fx_one, |_| None).await.unwrap();
    assert!(matches!(
        out1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coord.metrics().incomplete_cash_cycles, 1);
    assert!(coord.metrics().unpriced_loss_reserve_usd > 0.0);
    assert!(!coord.incomplete_cash_entry_blocked());

    // Cycle 2 (voluntary exit) -> incomplete_cash_cycles = 2 (>= limit 2!).
    clock.advance_ms(100);
    p_sim.set_book(mk_book(T0 + 100, "100.05", "100.07"));
    h_sim.set_book(mk_book(T0 + 100, "99.98", "100.00"));
    let out2 = coord.step_live(&clock, fx_one, |_| None).await.unwrap();
    assert!(matches!(
        out2,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert_eq!(coord.metrics().incomplete_cash_cycles, 2);
    assert!(coord.incomplete_cash_entry_blocked());

    // Even after a healthy authoritative reconcile clears intra_window_unpriced_reserve_usd,
    // the persistent max_incomplete_cash_cycles count latch MUST still block new entries!
    p_sim.set_position(Decimal::ZERO);
    h_sim.set_position(Decimal::ZERO);
    coord.reconcile_from_venues(T0 + 200).await.unwrap();
    assert_eq!(coord.intra_window_unpriced_reserve_usd(), 0.0);
    assert!(coord.incomplete_cash_entry_blocked());

    clock.advance_ms(200);
    p_sim.set_book(mk_book(T0 + 300, "99.38", "99.40"));
    h_sim.set_book(mk_book(T0 + 300, "100.00", "100.02"));
    let pre_orders = p_sim.submitted_orders().len();
    let out_blocked = coord.step_live(&clock, fx_one, |_| None).await.unwrap();
    assert_eq!(
        out_blocked,
        PairStepOutcome::Hold {
            reason: "incomplete_cash_cycles_limit".to_owned()
        }
    );
    assert_eq!(p_sim.submitted_orders().len(), pre_orders);

    // Priority-0 single-leg residual reduction MUST remain 100% UNBLOCKED even while latched!
    p_sim.set_position(dec("1"));
    h_sim.set_position(Decimal::ZERO);
    coord.reconcile_from_venues(T0 + 400).await.unwrap();
    clock.advance_ms(150);
    p_sim.set_book(mk_book(T0 + 450, "100.00", "100.02"));
    h_sim.set_book(mk_book(T0 + 450, "100.00", "100.02"));
    let out_p0 = coord.step_live(&clock, fx_one, |_| None).await.unwrap();
    assert!(matches!(
        out_p0,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));

    // Balanced exit (voluntary) MUST also remain 100% UNBLOCKED while latched!
    p_sim.set_position(dec("1"));
    h_sim.set_position(dec("-1"));
    coord.reconcile_from_venues(T0 + 600).await.unwrap();
    clock.advance_ms(200);
    p_sim.set_book(mk_book(T0 + 650, "100.10", "100.12"));
    h_sim.set_book(mk_book(T0 + 650, "99.95", "99.97"));
    let out_exit = coord.step_live(&clock, fx_one, |_| None).await.unwrap();
    assert!(matches!(
        out_exit,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));

    // Setting max_incomplete_cash_cycles = 0 disables the count latch cleanly.
    let cfg_disabled = m13_cfg("USDC", "USDC", 0, 0.25);
    let p_sim2 = SimVenuePort::new(cfg_disabled.primary.clone(), 500.0).unwrap();
    let h_sim2 = SimVenuePort::new(cfg_disabled.hedge.clone(), 500.0).unwrap();
    let coord_disabled = PairBasisCoordinator::new(
        cfg_disabled,
        p_sim2,
        h_sim2,
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    assert!(!coord_disabled.incomplete_cash_entry_blocked());
}

#[tokio::test]
async fn intra_window_unpriced_reserve_trips_daily_loss_before_reconcile_and_clears_on_healthy_reconcile()
 {
    let clock = VirtualClock::new(T0);
    // Tight 1% daily loss limit ($10 on $1,000 equity); disable count latch (0) to isolate reserve.
    let mut cfg = m13_cfg("USDG", "USDC", 0, 0.01);
    cfg.clip_usd = 1_000.0;
    cfg.max_order_usd = 1_000.0;
    cfg.max_notional_usd = 1_500.0;
    cfg.max_total_notional_usd = 2_000.0;
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p_sim.set_book(mk_book(T0, "100.00", "100.02"));
    h_sim.set_book(mk_book(T0, "100.00", "100.02"));
    p_sim.set_position(dec("10"));
    h_sim.set_position(Decimal::ZERO);
    p_sim.push_outcome(SimOrderOutcome::FillFull);

    let mut p_port = StripVwapPort::new(p_sim.clone(), &clock);
    p_port.strip_fill_price = true;
    p_port.backfill_advance_ms = 20_000; // expires FX during backfill
    let h_port = StripVwapPort::new(h_sim.clone(), &clock);
    let mut coord =
        PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    coord.reconcile_from_venues(T0).await.unwrap();

    // P0 reduce fills 10.0 @ 100.00 ($1,000) with missing VWAP & dropped FX:
    // fx_upper = 1.50, worst_bps = 10 + 25 + 30 = 65 bp => reserve = $1,000 * 1.50 * 0.0065 = $9.75.
    // Use 12.0 qty or 2nd fill? Let's make slippage_bps / qty clear > $10.00! Wait: 10 * 100 * 1.5 * 65bp = $9.75,
    // so let's push 11.0 residual => 11 * 100 * 1.5 * 65bp = $10.725 > $10.00 daily loss budget!
    p_sim.set_position(dec("11"));
    coord.reconcile_from_venues(T0).await.unwrap();
    // Increase max_order_usd via direct single reduce or single-slice $1,100 cap:
    let decision_fx = FxQuote::new(1.0, 1.0, T0).with_sided_bbo(1.0, 1.0, 1.0, 1.0);
    let out_p0 = coord
        .step_live(
            &clock,
            move |_, _, now_ms| (now_ms <= T0).then_some(decision_fx),
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out_p0,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("10")
    ));
    // Now reduce the remaining 1.0 residual too (still unpriced) => total reserve = $10.725 > $10.00!
    let t1 = clock.now_unix_ms();
    p_sim.set_book(mk_book(t1, "100.00", "100.02"));
    h_sim.set_book(mk_book(t1, "100.00", "100.02"));
    p_sim.push_outcome(SimOrderOutcome::FillFull);
    let out_p0_2 = coord
        .step_live(&clock, |_, _, _| None, |_| None)
        .await
        .unwrap();
    assert!(matches!(
        out_p0_2,
        PairStepOutcome::SingleLegReduced {
            leg: LegRole::Primary,
            filled
        } if filled == dec("1")
    ));
    assert!(
        coord.intra_window_unpriced_reserve_usd() > 10.0,
        "expected > $10 reserve, got {}",
        coord.intra_window_unpriced_reserve_usd()
    );

    // Before next reconcile, a flat entry (+60 bp > 45 bp) with valid fresh FX MUST be blocked by unpriced reserve!
    let t2 = clock.now_unix_ms();
    p_sim.set_book(mk_book(t2, "99.38", "99.40"));
    h_sim.set_book(mk_book(t2, "100.00", "100.02"));
    let pre_orders = p_sim.submitted_orders().len();
    let out_blocked = coord
        .step_live(
            &clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts).with_sided_bbo(1.0, 1.0, 1.0, 1.0)),
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(
        out_blocked,
        PairStepOutcome::Hold {
            reason: "daily_loss_unpriced_reserve_breach".to_owned()
        }
    );
    assert_eq!(p_sim.submitted_orders().len(), pre_orders);

    // Healthy authoritative reconcile clears intra_window_unpriced_reserve_usd while preserving
    // cumulative unpriced_loss_reserve_usd telemetry, unblocking entries.
    let saved_cum = coord.metrics().unpriced_loss_reserve_usd;
    p_sim.set_position(Decimal::ZERO);
    h_sim.set_position(Decimal::ZERO);
    p_sim.set_equity(500.0);
    h_sim.set_equity(500.0);
    coord.reconcile_from_venues(t2 + 100).await.unwrap();
    assert_eq!(coord.intra_window_unpriced_reserve_usd(), 0.0);
    assert_eq!(coord.metrics().unpriced_loss_reserve_usd, saved_cum);
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t2 + 100, None),
        None
    );
}

#[test]
fn effective_equity_after_reserve_and_non_finite_inputs_fail_closed() {
    let dl = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(T0)).unwrap();
    assert_eq!(effective_equity_after_reserve(1_000.0, 20.0), 980.0);
    assert!(!dl.would_breach(
        effective_equity_after_reserve(1_000.0, 20.0),
        utc_day_from_ms(T0)
    ));
    assert!(dl.would_breach(
        effective_equity_after_reserve(1_000.0, 60.0),
        utc_day_from_ms(T0)
    ));
    for (eq, res) in [
        (1_000.0, f64::INFINITY),
        (1_000.0, f64::NAN),
        (f64::NAN, 0.0),
        (f64::INFINITY, 10.0),
    ] {
        let eff = effective_equity_after_reserve(eq, res);
        assert!(eff.is_nan(), "expected NaN for ({eq}, {res}), got {eff}");
        assert!(dl.would_breach(eff, utc_day_from_ms(T0)));
    }
}

#[test]
fn zero_fee_zero_slippage_nan_rate_and_missing_ref_px_reserve_never_under_reserves() {
    // [P1-3]: same-currency 0 bp fee + 0 bp slippage MUST still reserve via MIN_FLATTEN_SLIPPAGE_BPS.
    let mut cfg = m13_cfg("USDC", "USDC", 0, 0.05);
    cfg.primary.taker_fee_bps = 0.0;
    cfg.hedge.taker_fee_bps = 0.0;
    cfg.slippage_bps = 1.0;
    cfg.orphan_unwind_slippage_bps = 1.0;
    cfg.clip_usd = 100.0;
    cfg.max_order_usd = 100.0;
    cfg.max_notional_usd = 1_000.0;
    cfg.max_total_notional_usd = 1_000.0;
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p_sim, h_sim, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    coord.cfg.slippage_bps = 0.0;
    coord.cfg.orphan_unwind_slippage_bps = 0.0;

    // 10.0 @ $100 = $1,000 notional -> floored at MIN_FLATTEN_SLIPPAGE_BPS (> 0, NEVER $0.00!).
    let res_zero_cfg =
        coord.conservative_unpriced_leg_reserve_usd(dec("10"), None, Some(dec("100")), 0.0);
    let expected_floor = 1_000.0 * (super::super::MIN_FLATTEN_SLIPPAGE_BPS / 10_000.0);
    assert!(
        res_zero_cfg >= expected_floor - 1e-12 && res_zero_cfg > 0.0,
        "zero-fee/zero-slippage positive fill must reserve >= {expected_floor}, got {res_zero_cfg}"
    );

    // Missing ref_px fallback must size against max_notional_usd ($1,000), NOT max_order_usd ($100).
    let res_missing_px = coord.conservative_unpriced_leg_reserve_usd(dec("10"), None, None, 0.0);
    assert!(
        (res_missing_px - expected_floor).abs() < 1e-9,
        "missing ref_px must fall back to max_notional_usd ($1,000 -> {expected_floor}), got {res_missing_px}"
    );

    // Non-finite taker_fee_bps must fail closed to INFINITY (never collapsed by .max(0.0)).
    let res_nan =
        coord.conservative_unpriced_leg_reserve_usd(dec("1"), None, Some(dec("100")), f64::NAN);
    assert!(
        res_nan.is_infinite(),
        "NaN rate must return INFINITY, got {res_nan}"
    );
}
