//! Regression suite for Milestone 11:
//! - Pillar 11A: Zero-I/O post-Leg-1 SHM fast-book Leg-2 pricing for entry Attempt #1
//!   (favorable tightening, bounded adverse widening saving missed IOCs / orphan unwinds,
//!   flash-crash & `leg1_edge_bounded_min_net_bps` hard caps, corrupt/stale/regressed/conflict
//!   SHM rejection, and cross-stablecoin `second_leg == Primary` sided FX scaling).
//! - Pillar 11B: Post-backfill/unwind live-FX settlement revalidation at `done_ms`
//!   (expired `decision_fx`, live FX dropout / corrupt `> 5_000 bp` print, live genuine depeg
//!   refresh, and non-blocking passive shutdown drain expiry without a live FX callback).

use super::PairBasisCoordinator;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{dec, fx_one, test_book_sz, test_cfg, test_spec};
use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, PairStepOutcome};
use aleph_domain::{Clock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// Port wrapper counting REST `fetch_book` calls and advancing a shared `VirtualClock` on submit
/// or fill-VWAP backfill to simulate multi-second recovery/backfill latency deterministically.
#[derive(Clone)]
struct CountingTimedPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    fetch_calls: Arc<AtomicUsize>,
    submitted: Arc<Mutex<Vec<VenueOrderReq>>>,
    submit_advance_ms: u64,
    backfill_advance_ms: u64,
    backfill_vwap: Option<Decimal>,
    strip_fill_price: bool,
    strict_ioc_limit: bool,
}

impl CountingTimedPort {
    fn new(sim: SimVenuePort, clock: &VirtualClock) -> Self {
        Self {
            sim,
            clock: clock.clone(),
            fetch_calls: Arc::new(AtomicUsize::new(0)),
            submitted: Arc::new(Mutex::new(Vec::new())),
            submit_advance_ms: 0,
            backfill_advance_ms: 0,
            backfill_vwap: None,
            strip_fill_price: false,
            strict_ioc_limit: false,
        }
    }

    fn fetch_count(&self) -> usize {
        self.fetch_calls.load(Ordering::SeqCst)
    }

    fn submitted_orders(&self) -> Vec<VenueOrderReq> {
        self.submitted.lock().unwrap().clone()
    }
}

#[async_trait]
impl VenuePort for CountingTimedPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.fetch_calls.fetch_add(1, Ordering::SeqCst);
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
        self.submitted.lock().unwrap().push(req.clone());
        if self.submit_advance_ms > 0 {
            self.clock.advance_ms(self.submit_advance_ms);
        }
        if self.strict_ioc_limit && req.tif == OrderTimeInForce::Ioc {
            let live = self.sim.fetch_book(self.clock.now_unix_ms()).await?;
            let crosses = if req.is_buy {
                req.limit_price >= live.ask_px
            } else {
                req.limit_price <= live.bid_px
            };
            if !crosses {
                return Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some("sim-ioc-miss".to_owned()),
                    status: VenueOrderStatus::Rejected,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("ioc_unmarketable".to_owned()),
                });
            }
        }
        let mut res = self.sim.submit_order(req).await?;
        if self.strip_fill_price {
            res.avg_fill_price = None;
            if res.exchange_order_id.is_none() {
                res.exchange_order_id = Some("sim-backfill-oid".to_owned());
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

fn entry_cfg(
    first_leg: LegRole,
    primary_ccy: &str,
    hedge_ccy: &str,
    min_net_bps: Option<f64>,
) -> PairBasisConfig {
    let p = mk_spec(VenueKind::Arcus, "M11-USD", primary_ccy);
    let h = mk_spec(VenueKind::TradeXyz, "xyz:M11", hedge_ccy);
    let mut cfg = test_cfg("m11_entry_reprice", p, h);
    cfg.first_leg_override = Some(first_leg);
    cfg.entry_bp = 10.0;
    cfg.exit_bp = 0.0;
    cfg.slippage_bps = 8.0;
    cfg.orphan_unwind_slippage_bps = 25.0;
    cfg.clip_usd = 25.0;
    cfg.max_order_usd = 50.0;
    cfg.max_notional_usd = 100.0;
    cfg.max_total_notional_usd = 100.0;
    cfg.leg1_edge_bounded_min_net_bps = min_net_bps;
    cfg.cross_stablecoin_max_fx_age_ms = 60_000;
    cfg
}

#[tokio::test]
async fn m11a_entry_fast_book_tightens_on_favorable_and_saves_modest_adverse_without_rest() {
    // 1. Favorable move during Leg-1 RTT: Hedge bid jumps 100.20 -> 100.35 after Leg-1 submits.
    //    Attempt #1 MUST tighten SELL limit from stale 100.11984 to ~100.26972 with ZERO extra REST.
    {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDC", "USDC", None);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        h_sim.set_fast_book_max_age_ms(Some(5_000));
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));

        let h_cb = h_sim.clone();
        let clk_cb = clock.clone();
        p_sim.on_next_submit(move || {
            clk_cb.advance_ms(50);
            h_cb.set_book(mk_book(T0 + 50, "100.35", "100.37"));
        });
        let p_port = CountingTimedPort::new(p_sim.clone(), &clock);
        let h_port = CountingTimedPort::new(h_sim.clone(), &clock);
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_port,
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let out = c.step_live(&clock, fx_one, |_| None).await.unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                orphan_unwound,
                residual,
                ..
            } if orphan_unwound.is_zero() && residual.is_zero()
        ));
        // Decision fetch only (1 REST call on Hedge); Attempt #1 repricing used ZERO REST.
        assert_eq!(h_port.fetch_count(), 1);
        let h_orders = h_sim.submitted_orders();
        assert_eq!(h_orders.len(), 1);
        assert_eq!(h_orders[0].tif, OrderTimeInForce::Ioc);
        assert!(
            h_orders[0].limit_price > dec("100.25") && h_orders[0].limit_price <= dec("100.35"),
            "favorable jump must tighten SELL limit near 100.35*(1-8bp)=100.26972, got {}",
            h_orders[0].limit_price
        );
    }

    // 2. Modest adverse move during Leg-1 RTT: Hedge bid dips 100.20 -> 100.10 (below stale
    //    second_px = 100.11984, but well inside 25bp unwind cap 99.9495 AND edge floor 100.046).
    //    With SHM fast book -> Attempt #1 widens cleanly and fills with ZERO orphan unwind!
    //    Without SHM fast book -> stale 100.11984 misses 100.10 and triggers orphan unwind!
    for fast_enabled in [true, false] {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDC", "USDC", Some(1.0));
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        if fast_enabled {
            h_sim.set_fast_book_max_age_ms(Some(5_000));
        }
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));

        let h_cb = h_sim.clone();
        let clk_cb = clock.clone();
        p_sim.on_next_submit(move || {
            clk_cb.advance_ms(50);
            h_cb.set_book(mk_book(T0 + 50, "100.10", "100.12"));
        });
        let p_port = CountingTimedPort::new(p_sim.clone(), &clock);
        let mut h_port = CountingTimedPort::new(h_sim.clone(), &clock);
        h_port.strict_ioc_limit = true;
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_port,
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let out = c.step_live(&clock, fx_one, |_| None).await.unwrap();
        assert_eq!(
            h_port.fetch_count(),
            1,
            "fast={fast_enabled}: zero extra REST"
        );
        match out {
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                second_filled,
                orphan_unwound,
                residual,
                ..
            } => {
                assert!(residual.is_zero(), "fast={fast_enabled}");
                if fast_enabled {
                    assert!(second_filled > Decimal::ZERO);
                    assert!(
                        orphan_unwound.is_zero(),
                        "fast-book Attempt-1 repricing must save the modest adverse dip without orphan unwind"
                    );
                } else {
                    assert!(second_filled.is_zero());
                    assert!(
                        orphan_unwound > Decimal::ZERO,
                        "control without fast book misses stale 100.12 against 100.10 and unwinds"
                    );
                }
            }
            other => panic!("fast={fast_enabled}: unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn m11a_entry_fast_book_refuses_flash_crash_chase_edge_floor_breach_and_corrupt_shm() {
    // 1. Flash crash on Hedge (100.20 -> 98.00, -220bp >> 25bp unwind cap): Attempt #1 MUST NOT
    //    widen past stale 100.11984 and MUST cleanly orphan-unwind Leg-1 instead of filling at 98!
    {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDC", "USDC", None);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        h_sim.set_fast_book_max_age_ms(Some(5_000));
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));

        let h_cb = h_sim.clone();
        let clk_cb = clock.clone();
        p_sim.on_next_submit(move || {
            clk_cb.advance_ms(50);
            h_cb.set_book(mk_book(T0 + 50, "98.00", "98.02"));
        });
        let mut h_port = CountingTimedPort::new(h_sim.clone(), &clock);
        h_port.strict_ioc_limit = true;
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_port.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let out = c.step_live(&clock, fx_one, |_| None).await.unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                second_filled,
                orphan_unwound,
                residual,
                ..
            } if second_filled.is_zero() && orphan_unwound > Decimal::ZERO && residual.is_zero()
        ));
        let h_orders = h_port.submitted_orders();
        assert_eq!(h_orders.len(), 1);
        assert!(
            h_orders[0].limit_price >= dec("100.11"),
            "flash crash must never widen Leg-2 SELL below stale limit, got {}",
            h_orders[0].limit_price
        );
    }

    // 2. Bounded entry (`leg1_edge_bounded_min_net_bps = Some(6.0)`): required gross floor against
    //    Leg-1 fill 100.00 is ~100.096 (6bp net + 3.6bp round-trip fees), so decision second_px
    //    (100.11984) enters cleanly. Then Hedge bid dips 100.20 -> 100.08 (inside 25bp unwind cap
    //    99.95, but below 100.096 floor!). Must refuse widening below floor and orphan-unwind!
    {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDC", "USDC", Some(6.0));
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        h_sim.set_fast_book_max_age_ms(Some(5_000));
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));

        let h_cb = h_sim.clone();
        let clk_cb = clock.clone();
        p_sim.on_next_submit(move || {
            clk_cb.advance_ms(50);
            h_cb.set_book(mk_book(T0 + 50, "100.08", "100.10"));
        });
        let mut h_port = CountingTimedPort::new(h_sim.clone(), &clock);
        h_port.strict_ioc_limit = true;
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_port,
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let out = c.step_live(&clock, fx_one, |_| None).await.unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                second_filled,
                orphan_unwound,
                ..
            } if second_filled.is_zero() && orphan_unwound > Decimal::ZERO
        ));
    }

    // 3. Corrupt / regressed / same-source-conflict SHM snapshot after Leg-1 MUST fall back cleanly
    //    to decision-time `second_px` (never accepting bad SHM prices).
    for (label, bad_book) in [
        ("regressed_source", mk_book(T0 - 10, "100.35", "100.37")),
        ("same_source_conflict", mk_book(T0, "100.35", "100.37")),
        (
            "crossed_bbo",
            NormalizedLegBook {
                source_ms: T0 + 50,
                receipt_ms: T0 + 50,
                bid_px: dec("100.40"),
                bid_sz: dec("10"),
                ask_px: dec("100.30"),
                ask_sz: dec("10"),
                bids: vec![(dec("100.40"), dec("10"))],
                asks: vec![(dec("100.30"), dec("10"))],
            },
        ),
        (
            "future_skewed",
            NormalizedLegBook {
                source_ms: T0 + 20_000,
                receipt_ms: T0 + 50,
                bid_px: dec("100.35"),
                bid_sz: dec("10"),
                ask_px: dec("100.37"),
                ask_sz: dec("10"),
                bids: vec![(dec("100.35"), dec("10"))],
                asks: vec![(dec("100.37"), dec("10"))],
            },
        ),
    ] {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDC", "USDC", None);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        h_sim.set_fast_book_max_age_ms(Some(5_000));
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));

        let h_cb = h_sim.clone();
        let clk_cb = clock.clone();
        let bad_c = bad_book.clone();
        p_sim.on_next_submit(move || {
            clk_cb.advance_ms(50);
            h_cb.set_book(bad_c);
        });
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let _ = c.step_live(&clock, fx_one, |_| None).await.unwrap();
        let h_orders = h_sim.submitted_orders();
        assert_eq!(h_orders.len(), 1, "{label}");
        assert!(
            h_orders[0].limit_price < dec("100.13"),
            "{label}: rejected SHM must fall back to stale second_px (~100.11984), got {}",
            h_orders[0].limit_price
        );
    }
}

#[tokio::test]
async fn m11a_cross_stablecoin_second_is_primary_respects_sided_fx_on_entry_reprice() {
    // First leg = Hedge (USDC), Second leg = Primary (USDG).
    // Sell Hedge @ 100.20 USDC, Buy Primary @ ~100.00 USDG (USDG = 0.9990 -> 99.90 USDC).
    // During Leg-1 RTT, Primary ask rises modestly 100.00 -> 100.10 (above stale second_px
    // 100.08, inside unwind cap 100.25 and FX-adjusted net-edge floor). Sided-FX Attempt-1
    // repricing MUST save the entry cleanly without orphan unwind.
    let clock = VirtualClock::new(T0);
    let cfg = entry_cfg(LegRole::Hedge, "USDG", "USDC", Some(1.0));
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p_sim.set_fast_book_max_age_ms(Some(5_000));
    p_sim.set_book(mk_book(T0, "99.98", "100.00"));
    h_sim.set_book(mk_book(T0, "100.20", "100.22"));

    let p_cb = p_sim.clone();
    let clk_cb = clock.clone();
    h_sim.on_next_submit(move || {
        clk_cb.advance_ms(50);
        p_cb.set_book(mk_book(T0 + 50, "100.08", "100.10"));
    });
    let mut p_port = CountingTimedPort::new(p_sim.clone(), &clock);
    p_port.strict_ioc_limit = true;
    let mut c = PairBasisCoordinator::new(
        cfg,
        p_port.clone(),
        h_sim.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();

    let out = c
        .step_live(
            &clock,
            |_, _, ts| Some(FxQuote::new(0.9990, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(p_port.fetch_count(), 1, "zero extra REST on Primary Leg-2");
    let p_orders = p_port.submitted_orders();
    assert_eq!(p_orders.len(), 1);
    assert!(
        p_orders[0].limit_price >= dec("100.10"),
        "sided-FX Attempt-1 repricing must lift Primary BUY limit to cross 100.10, got {}",
        p_orders[0].limit_price
    );
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted {
            kind: "enter",
            first_leg: LegRole::Hedge,
            second_filled,
            orphan_unwound,
            residual,
            ..
        } if second_filled > Decimal::ZERO && orphan_unwound.is_zero() && residual.is_zero()
    ));
}

#[tokio::test]
async fn m11b_post_backfill_and_unwind_revalidates_fx_expiry_corrupt_depeg_and_live_refresh() {
    // 1. FX quote is valid at decision time (55s old < 60s max_fx_age_ms), then Leg-1/backfill
    //    advances clock by 10s (now 65s old > 60s at `done_ms`). Settlement MUST degrade cleanly
    //    to `fx_basis == "missing"` and `realized_edge_bps == None` (never feeding stale FX)!
    {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDG", "USDC", None);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));
        // Force VWAP backfill by stripping avg_fill_price on Leg-1, and advance clock by 10s
        // inside `resolve_order_fill_vwap`.
        let mut p_port = CountingTimedPort::new(p_sim.clone(), &clock);
        p_port.strip_fill_price = true;
        p_port.backfill_advance_ms = 10_000;
        p_port.backfill_vwap = Some(dec("100.00"));
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_port,
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let aging_fx = FxQuote::new(1.0, 1.0, T0 - 55_000);
        let out = c
            .step_live(&clock, |_, _, _| Some(aging_fx), |_| None)
            .await
            .unwrap();
        match out {
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                realized_edge_bps,
                cash,
                ..
            } => {
                assert_eq!(
                    cash.fx_basis, "missing",
                    "FX that expired during VWAP backfill must degrade to missing"
                );
                assert_eq!(realized_edge_bps, None);
                assert_eq!(cash.est_net_cash_usd, None);
                assert_eq!(c.metrics().incomplete_cash_cycles, 1);
            }
            other => panic!("expected PairedExecuted enter with missing fx_basis, got {other:?}"),
        }
    }

    // 2. Multi-step orphan unwind where live FX drops to `None` OR prints corrupt `0.40`
    //    (> 5_000 bp) after Leg-1 submits -> MUST degrade to `fx_basis == "missing"`.
    for (label, post_fx) in [
        ("post_unwind_fx_none", None),
        (
            "post_unwind_fx_corrupt_depeg",
            Some(FxQuote::new(0.40, 1.0, T0 + 2_000)),
        ),
    ] {
        let clock = VirtualClock::new(T0);
        let cfg = entry_cfg(LegRole::Primary, "USDG", "USDC", None);
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        p_sim.set_book(mk_book(T0, "99.98", "100.00"));
        h_sim.set_book(mk_book(T0, "100.20", "100.22"));
        h_sim.push_outcome(SimOrderOutcome::FillRatio(dec("0.5")));
        let mut p_port = CountingTimedPort::new(p_sim.clone(), &clock);
        p_port.submit_advance_ms = 1_000;
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_port,
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();

        let out = c
            .step_live(
                &clock,
                |_, _, ts| {
                    if ts <= T0 {
                        Some(FxQuote::new(1.0, 1.0, T0))
                    } else {
                        post_fx
                    }
                },
                |_| None,
            )
            .await
            .unwrap();
        match out {
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                orphan_unwound,
                realized_edge_bps,
                cash,
                ..
            } => {
                assert!(orphan_unwound > Decimal::ZERO, "{label}");
                assert_eq!(cash.fx_basis, "missing", "{label}");
                assert_eq!(realized_edge_bps, None, "{label}");
                assert_eq!(cash.est_net_cash_usd, None, "{label}");
            }
            other => panic!("{label}: expected PairedExecuted enter, got {other:?}"),
        }
    }

    // 3. Shutdown drain of non-blocking passive exit (`live_fx_sample == None`): `decision_fx`
    //    was valid at rest submission (55s old), then drain + Leg-2 runs 10s later -> `done_ms`
    //    exceeds `cross_stablecoin_max_fx_age_ms` so settlement degrades cleanly to `"missing"`!
    {
        let clock = VirtualClock::new(T0);
        let mut cfg = entry_cfg(LegRole::Primary, "USDG", "USDC", None);
        cfg.passive_exit_wait_ms = 5_000;
        cfg.non_blocking_passive_supervision = true;
        let p_sim = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h_sim = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        p_sim.set_position(dec("0.20"));
        h_sim.set_position(dec("-0.20"));
        p_sim.set_book(mk_book(T0, "100.05", "100.08"));
        h_sim.set_book(mk_book(T0, "99.98", "100.00"));
        p_sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        let mut c = PairBasisCoordinator::new(
            cfg,
            p_sim.clone(),
            h_sim.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.reconcile_from_venues(T0).await.unwrap();
        let aging_fx = FxQuote::new(1.0, 1.0, T0 - 55_000);
        let resting = c
            .step_live(&clock, |_, _, _| Some(aging_fx), |_| None)
            .await
            .unwrap();
        assert!(matches!(
            resting,
            PairStepOutcome::Hold { ref reason } if reason == "passive_exit_resting"
        ));
        assert!(c.has_active_passive_exit());

        // Advance clock by 10s (decision_fx is now 65s old > 60s) and drain without live FX callback!
        let drain_now = T0 + 10_000;
        let drained = c
            .drain_active_passive_exit_for_shutdown(
                &|| drain_now,
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap()
            .expect("shutdown drain must settle active passive exit");
        match drained {
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                realized_edge_bps,
                cash,
                ..
            } => {
                assert_eq!(cash.fx_basis, "missing");
                assert_eq!(realized_edge_bps, None);
                assert_eq!(cash.est_net_cash_usd, None);
            }
            other => panic!("expected shutdown drain exit with missing fx_basis, got {other:?}"),
        }
    }
}
