//! Permanent regressions for `review-30ee9bd7`:
//! - P1-1: Single-leg emergency reduction records trusted hedge jump-velocity samples before
//!   returning `EmergencyReducePrimary`/`EmergencyReduceHedge`.
//! - P1-2: Unwind/fill valuation fencing covers both subsequent fills under unverified state and
//!   expired `SameSourceDuplicate` unwind fills without clobbering companion pins on fallback.
//! - P2: Merged valuation window expiry (`valid_window_cap`) blocks flat-slot re-entry at both
//!   decision time (`admit_raw_books`) and dispatch time (`entry::Guard`) even with refresh lock off.

use super::*;
use crate::runtime::pair_basis_portfolio::{
    SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::runtime::venue_port::{VenueAccountState, VenueOrderReq, VenueOrderResult, VenuePort};
use aleph_domain::{Clock, VirtualClock};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone)]
struct TimedFillPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    cancel_ms: u64,
    fill_ms: u64,
    first_submit_advances: bool,
    fail_fetch_after_cancel: bool,
    swap_unwind_book: Option<NormalizedLegBook>,
    submit_sleep_ms: u64,
}

impl TimedFillPort {
    fn new(
        sim: SimVenuePort,
        clock: &VirtualClock,
        cancel_ms: u64,
        fill_ms: u64,
        first_submit_advances: bool,
    ) -> Self {
        Self {
            sim,
            clock: clock.clone(),
            cancel_ms,
            fill_ms,
            first_submit_advances,
            fail_fetch_after_cancel: false,
            swap_unwind_book: None,
            submit_sleep_ms: 0,
        }
    }
}

#[async_trait::async_trait]
impl VenuePort for TimedFillPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
        if self.sim.submitted_orders().len() == 1 {
            if self.fail_fetch_after_cancel {
                anyhow::bail!("simulated_unwind_book_fetch_error");
            }
            if let Some(ref bk) = self.swap_unwind_book {
                self.sim.set_book(bk.clone());
                return Ok(bk.clone());
            }
        }
        self.sim.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> anyhow::Result<VenueAccountState> {
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> anyhow::Result<VenueOrderResult> {
        if self.first_submit_advances || !self.sim.submitted_orders().is_empty() {
            if self.submit_sleep_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.submit_sleep_ms)).await;
            }
            if self.fill_ms != 0 {
                self.clock
                    .set_ms(self.fill_ms.max(self.clock.now_unix_ms()));
            }
        }
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> anyhow::Result<usize> {
        self.sim.cancel_all().await
    }
    fn has_fast_book_feed(&self) -> bool {
        self.sim.has_fast_book_feed()
    }
    fn try_read_fast_book(&self, t: u64) -> Option<NormalizedLegBook> {
        if !self.sim.has_fast_book_feed() {
            return None;
        }
        if self.sim.submitted_orders().len() == 1 {
            if self.fail_fetch_after_cancel {
                return None;
            }
            if let Some(ref bk) = self.swap_unwind_book {
                self.sim.set_book(bk.clone());
                return Some(bk.clone());
            }
        }
        self.sim.try_read_fast_book(t)
    }
    fn has_fast_terminal_feed(&self) -> bool {
        self.sim.has_fast_terminal_feed()
    }
    fn try_poll_order_terminal_fast(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.sim.try_poll_order_terminal_fast(cid, oid)
    }
    async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> anyhow::Result<()> {
        if self.cancel_ms != 0 {
            self.clock.set_ms(self.cancel_ms);
        }
        self.sim.cancel_order(cid, oid).await
    }
    async fn query_order_terminal(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> anyhow::Result<Option<VenueOrderResult>> {
        self.sim.query_order_terminal(cid, oid).await
    }
}

fn fx(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

fn step_tag(out: PairStepOutcome) -> String {
    match out {
        PairStepOutcome::Hold { reason } => reason,
        PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
        PairStepOutcome::SingleLegReduced { .. } => "single_reduced".to_owned(),
        _ => "other".to_owned(),
    }
}

type TimedSlot = PairBasisCoordinator<TimedFillPort, TimedFillPort>;

#[allow(clippy::too_many_arguments)]
fn mk_timed_slot(
    name: &str,
    clk: &VirtualClock,
    cancel: u64,
    pfill: u64,
    hfill: u64,
    book2: Option<NormalizedLegBook>,
    fail_unwind_fetch: bool,
    first: bool,
) -> (TimedSlot, SimVenuePort, SimVenuePort) {
    let a = mk_spec(VenueKind::Arcus, &format!("{name}-USD"), 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}"), 0.30, 0.90, 0);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false);
    cfg.pair_id = format!("r30_{name}");
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.max_total_notional_usd = 100.0;
    cfg.max_notional_usd = 100.0;
    cfg.max_order_usd = 50.0;
    if cancel > 0 {
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
        cfg.slippage_bps = 90.0;
        cfg.orphan_unwind_slippage_bps = 100.0;
        cfg.max_venue_clock_skew_ms = 250;
    }
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let at = |dt| if dt == 0 { 0 } else { T0 + dt };
    let dp = TimedFillPort::new(p.clone(), clk, at(cancel), at(pfill), true);
    let mut dh = TimedFillPort::new(h.clone(), clk, 0, at(hfill), first);
    dh.fail_fetch_after_cancel = fail_unwind_fetch;
    dh.swap_unwind_book = book2;
    let c = PairBasisCoordinator::new(cfg, dp, dh, 1_000.0, utc_day_from_ms(T0), None).unwrap();
    (c, p, h)
}

fn thin_primary(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let mut p = book(T0 + ts, bid, ask);
    p.bid_sz = Decimal::new(2, 1);
    p.bids[0].1 = p.bid_sz;
    p
}

async fn check_sibling(c: TimedSlot, clk: &VirtualClock, cap: f64) -> (String, usize) {
    let (sib, p1, h1) = mk_timed_slot("AAPL", clk, 0, 0, 0, None, false, false);
    let mut coords = [c, sib];
    let ts_ms = clk.now_unix_ms();
    p1.set_book(book(ts_ms, "99.98", "100.00"));
    h1.set_book(book(ts_ms, "100.20", "100.22"));
    let s = SiblingBudgetSnapshot::capture(
        &coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    let act = coords[1]
        .step_live_with_valuation(&VirtualClock::new(ts_ms), fx, |ts, v| {
            let (win, agg, _, _) = s.with_slot(v);
            portfolio_notional_entry_block_reason(win, ts, agg, 20.0, cap, true, true)
        })
        .await
        .unwrap();
    (
        step_tag(act),
        p1.submitted_orders().len() + h1.submitted_orders().len(),
    )
}

#[tokio::test]
async fn single_leg_emergency_reduce_records_trusted_hedge_jump_velocity_matrix() {
    for leg in ["flat", "primary", "hedge"] {
        for mode in ["flash", "quiet", "regressed", "expired"] {
            for wait in [0_u64, 250] {
                let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
                let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.9, 0);
                let mut cfg = mk_cfg(a.clone(), b.clone(), false);
                cfg.max_order_usd = 50.0;
                cfg.first_leg_override = Some(LegRole::Primary);
                cfg.persist_ms = wait;
                cfg.post_trade_refresh_lock = true;
                cfg.toxicity_guard.enabled = true;
                cfg.toxicity_guard.jump_window_ms = 3_000;
                cfg.toxicity_guard.max_hedge_abs_move_bps = 15.0;
                cfg.toxicity_guard.max_entry_primary_age_ms = 2_000;
                cfg.toxicity_guard.max_entry_hedge_age_ms = 2_000;
                cfg.toxicity_guard.max_entry_combined_spread_bps = 25.0;
                let p = SimVenuePort::new(a, 500.0).unwrap();
                let h = SimVenuePort::new(b, 500.0).unwrap();
                let mut c = PairBasisCoordinator::new(
                    cfg,
                    p.clone(),
                    h.clone(),
                    1_000.0,
                    utc_day_from_ms(T0),
                    None,
                )
                .unwrap();
                let act = |dt| VirtualClock::new(T0 + dt);
                p.set_book(book(T0 + 400, "100.00", "100.02"));
                h.set_book(book(T0 + 400, "100.00", "100.02"));
                c.step_live(&act(400), fx, |_| None).await.unwrap();
                if leg == "primary" {
                    p.set_position(Decimal::new(2, 1));
                }
                if leg == "hedge" {
                    h.set_position(Decimal::new(-2, 1));
                }
                c.reconcile_from_venues(T0 + 450).await.unwrap();
                let mut spike = if mode == "quiet" {
                    book(T0 + 500, "100.00", "100.02")
                } else {
                    book(T0 + 500, "100.80", "100.82")
                };
                p.set_book(spike.clone());
                if mode == "regressed" {
                    spike.source_ms = T0 + 390;
                }
                h.set_book(spike);
                let exit = step_tag(c.step_live(&act(500), fx, |_| None).await.unwrap());
                if leg != "flat" {
                    assert_eq!(exit, "single_reduced", "leg={leg} mode={mode} wait={wait}");
                }
                assert!(p.position().is_zero() && h.position().is_zero());
                let pre = p.submitted_orders().len() + h.submitted_orders().len();
                let mut steps = Vec::new();
                let start = if mode == "expired" { 3_600_u64 } else { 600 };
                for dt in [start, start + 250] {
                    p.set_book(book(T0 + dt, "99.78", "99.80"));
                    h.set_book(book(T0 + dt, "100.00", "100.02"));
                    steps.push(step_tag(c.step_live(&act(dt), fx, |_| None).await.unwrap()));
                    if wait == 0 {
                        break;
                    }
                }
                let added = p.submitted_orders().len() + h.submitted_orders().len() - pre;
                if mode == "flash" {
                    assert_eq!(added, 0, "leg={leg} wait={wait} steps={steps:?}");
                    assert!(
                        steps.iter().all(|s| s == "toxicity_hedge_jump_velocity"),
                        "leg={leg} wait={wait} steps={steps:?}"
                    );
                } else {
                    assert_eq!(
                        added, 2,
                        "leg={leg} mode={mode} wait={wait} steps={steps:?}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn partial_fill_unverified_unwind_fences_post_fill_clock_across_120_case_matrix() {
    for fast in [false, true] {
        for original in ["skew", "regressed", "conflict"] {
            for kind in ["behind", "duplicate", "invalid", "after"] {
                for rx in [510_u64, 540, 650, 759, 780] {
                    let clk = VirtualClock::new(T0 + 500);
                    let mut b2 = book(T0 + 475, "100.70", "100.72");
                    b2.source_ms = T0 + 460;
                    if kind == "duplicate" {
                        b2 = book(T0 + 475, "100.00", "100.02");
                        b2.source_ms = T0 + 300;
                    }
                    if kind == "invalid" {
                        b2.source_ms = T0 + 1_220;
                    }
                    if kind == "after" {
                        b2.receipt_ms = T0 + 520;
                    }
                    let (mut c, p, h) =
                        mk_timed_slot("NVDA", &clk, 520, 0, 760, Some(b2), false, false);
                    p.set_position(Decimal::new(6, 1));
                    h.set_position(Decimal::new(-6, 1));
                    c.reconcile_from_venues(T0 + 250).await.unwrap();
                    p.set_fast_terminal_push(true);
                    if fast {
                        h.set_fast_book_max_age_ms(Some(5_000));
                    }
                    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
                        fill_on_cancel_ratio: Decimal::ONE,
                    });
                    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
                    h.push_outcome(SimOrderOutcome::FillFull);
                    let mut a = book(T0 + 400, "100.00", "100.02");
                    a.source_ms = T0 + 300;
                    p.set_book(thin_primary(400, "100.03", "100.05"));
                    h.set_book(a);
                    let mut b1 = book(T0 + 450, "100.70", "100.72");
                    b1.source_ms = T0
                        + match original {
                            "skew" => 1_100,
                            "regressed" => 250,
                            _ => 300,
                        };
                    let out = c
                        .step_live(
                            &clk,
                            |u, v, t| {
                                h.set_book(b1.clone());
                                fx(u, v, t)
                            },
                            |_| None,
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        out,
                        PairStepOutcome::PairedExecuted {
                            kind: "exit",
                            orphan_unwound,
                            ..
                        } if orphan_unwound == Decimal::new(1, 1)
                    ));
                    assert_eq!(clk.now_unix_ms(), T0 + 760);
                    let ctx = format!("fast={fast} first={original} second={kind} rx={rx}");
                    if kind == "after" {
                        assert!(c.open_valuation_fresh_at(T0 + 760), "{ctx}");
                    } else {
                        assert!(!c.open_valuation_fresh_at(T0 + 760), "{ctx}");
                        assert!(c.open_notional_usd() >= 40.288 - 1e-5, "{ctx}");
                    }
                    clk.set_ms(T0 + 850);
                    let mut q = book(T0 + rx, "100.00", "100.02");
                    q.source_ms = T0 + 490;
                    h.set_book(q);
                    p.set_book(book(T0 + 850, "100.00", "100.02"));
                    c.step_live(&clk, fx, |_| None).await.unwrap();
                    let valid = c.open_valuation_fresh_at(T0 + 850);
                    let mark = c.open_notional_usd();
                    let (step, orders) = check_sibling(c, &clk, 60.05).await;
                    if kind != "after" && rx < 760 {
                        assert!(!valid, "{ctx}: prematurely healed");
                        assert!(mark >= 40.288 - 1e-5, "{ctx}: mark={mark}");
                        assert_eq!(orders, 0, "{ctx}: sibling breached cap ({step})");
                        assert_eq!(step, "stale_open_position_valuation", "{ctx}");
                    } else if kind == "after" && rx == 510 {
                        assert_eq!(orders, 0, "{ctx}: regressed rx=510 breached cap");
                        assert_eq!(step, "portfolio_notional_cap", "{ctx}");
                    } else {
                        assert!(valid, "{ctx}: post-fill control must heal");
                        assert_eq!(orders, 2, "{ctx}: post-fill control blocked ({step})");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn expired_duplicate_unwind_fill_fences_post_fill_clock_across_40_case_matrix() {
    for fast in [false, true] {
        for age in [4_990_u64, 5_000, 5_001, 5_040] {
            for rx in [549_u64, 551, 650, 759, 780] {
                let clk = VirtualClock::new(T0 + 500);
                let mut a = book(T0 + 550 - age, "100.70", "100.72");
                a.source_ms = T0 - 4_490;
                let mut dup = a.clone();
                dup.receipt_ms = T0 + 550;
                let (mut c, p, h) =
                    mk_timed_slot("NVDA", &clk, 0, 550, 760, Some(dup), false, false);
                p.set_position(Decimal::new(4, 1));
                h.set_position(Decimal::new(-4, 1));
                c.reconcile_from_venues(T0 + 250).await.unwrap();
                if fast {
                    h.set_fast_book_max_age_ms(Some(5_000));
                }
                p.set_book(thin_primary(400, "100.80", "100.82"));
                h.set_book(a);
                h.push_outcome(SimOrderOutcome::Reject("miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);
                let out = c.step_live(&clk, fx, |_| None).await.unwrap();
                assert!(matches!(
                    out,
                    PairStepOutcome::PairedExecuted {
                        kind: "exit",
                        orphan_unwound,
                        ..
                    } if orphan_unwound == Decimal::new(2, 1)
                ));
                assert_eq!(clk.now_unix_ms(), T0 + 760);
                let expired = age > 5_000;
                let ctx = format!("fast={fast} age={age} rx={rx}");
                assert_eq!(c.open_valuation_fresh_at(T0 + 550), !expired, "{ctx}");
                clk.set_ms(T0 + 850);
                let mut q = book(T0 + rx, "100.00", "100.02");
                q.source_ms = T0 + 490;
                h.set_book(q);
                p.set_book(book(T0 + 850, "100.00", "100.02"));
                c.step_live(&clk, fx, |_| None).await.unwrap();
                let valid = c.open_valuation_fresh_at(T0 + 850);
                let mark = c.open_notional_usd();
                let (step, orders) = check_sibling(c, &clk, 40.05).await;
                if (expired && rx < 760) || (!expired && rx == 549) {
                    assert!(!valid, "{ctx}: expected invalid valuation");
                    if expired {
                        assert!(mark >= 20.144 - 1e-5, "{ctx}: mark={mark}");
                    }
                    assert_eq!(orders, 0, "{ctx}: sibling breached cap ({step})");
                    assert_eq!(step, "stale_open_position_valuation", "{ctx}");
                } else {
                    assert!(valid, "{ctx}: healthy control must remain valid");
                    assert_eq!(orders, 2, "{ctx}: healthy control blocked ({step})");
                }
            }
        }
    }
}

#[tokio::test]
async fn merged_valuation_cap_expiry_blocks_flat_reopen_at_decision_and_dispatch() {
    let mk_slot = |lock: bool| {
        let primary = mk_spec(VenueKind::Arcus, "FLOOR-USD", 0.0, 2.25, 0);
        let hedge = mk_spec(VenueKind::TradeXyz, "xyz:FLOOR", 0.30, 0.90, 0);
        let mut cfg = mk_cfg(primary.clone(), hedge.clone(), false);
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.persist_ms = 0;
        cfg.post_trade_refresh_lock = lock;
        cfg.pair_id = "heal_FLOOR".to_owned();
        cfg.max_notional_usd = 60.0;
        cfg.max_total_notional_usd = 60.0;
        cfg.max_order_usd = 50.0;
        let p = SimVenuePort::new(primary, 500.0).unwrap();
        let h = SimVenuePort::new(hedge, 500.0).unwrap();
        let c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        (c, p, h)
    };
    let setup_healed = |lock: bool| async move {
        let (mut c, p, h) = mk_slot(lock);
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        c.reconcile_from_venues(T0 + 250).await.unwrap();
        p.set_book(book(T0 + 400, "110.12", "110.14"));
        let mut a = book(T0 + 400, "110.01", "110.03");
        a.source_ms = T0 - 4_990;
        h.set_book(a);
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut b = book(T0 + 380, "100.00", "100.02");
        b.source_ms = T0 + 5_600;
        let exit = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |u, v, t| {
                    h.set_book(b.clone());
                    fx(u, v, t)
                },
                |_| None,
            )
            .await
            .unwrap();
        assert_eq!(step_tag(exit), "exit");
        assert!(p.position().is_zero() && h.position().is_zero());
        b.receipt_ms = T0 + 650;
        p.set_book(book(T0 + 650, "100.00", "100.02"));
        h.set_book(b.clone());
        c.step_live(&VirtualClock::new(T0 + 650), fx, |_| None)
            .await
            .unwrap();
        (c, p, h, b)
    };

    for lock in [true, false] {
        for dt in [5_010_u64, 5_011, 5_379, 5_381] {
            for mode in ["same", "new"] {
                let (c, p, h, mut b) = setup_healed(lock).await;
                let pre = p.submitted_orders().len() + h.submitted_orders().len();
                b.receipt_ms = T0 + dt;
                if mode == "new" {
                    b.source_ms = T0 + 5_601;
                }
                p.set_book(book(T0 + dt, "99.76", "99.78"));
                h.set_book(b);
                let mut coords = [c];
                let s = SiblingBudgetSnapshot::capture(
                    &coords,
                    0,
                    coords[0].config().primary.venue.as_str(),
                    coords[0].config().hedge.venue.as_str(),
                );
                let step = step_tag(
                    coords[0]
                        .step_live_with_valuation(&VirtualClock::new(T0 + dt), fx, |ts, v| {
                            let (win, agg, _, _) = s.with_slot(v);
                            portfolio_notional_entry_block_reason(
                                win, ts, agg, 20.0, 20.0, true, true,
                            )
                        })
                        .await
                        .unwrap(),
                );
                let added = p.submitted_orders().len() + h.submitted_orders().len() - pre;
                let fresh = coords[0].open_valuation_fresh_at(T0 + dt);
                let ctx = format!("lock={lock} mode={mode} dt={dt} step={step}");
                if mode == "new" || (!lock && dt == 5_010) {
                    assert_eq!(added, 2, "{ctx}");
                    assert!(fresh, "{ctx}");
                    assert!(coords[0].open_notional_usd() <= 20.0 + 1e-6, "{ctx}");
                } else {
                    assert_eq!(added, 0, "{ctx}");
                    if dt == 5_011 || dt == 5_379 {
                        assert_eq!(step, "stale_hedge_valuation", "{ctx}");
                    } else if dt == 5_381 {
                        assert_eq!(step, "stale_hedge_book", "{ctx}");
                    } else {
                        assert_eq!(step, "awaiting_post_trade_refresh", "{ctx}");
                    }
                }
            }
        }
    }

    // Dispatch-time guard: decision at T0+5010 passes admit_raw_books, then clock advances +1ms
    // to T0+5011 before entry::Guard::check -> MUST block undispatched with stale_hedge_valuation.
    let (mut c, p, h, mut b) = setup_healed(false).await;
    let pre = p.submitted_orders().len() + h.submitted_orders().len();
    b.receipt_ms = T0 + 5_010;
    p.set_book(book(T0 + 5_010, "99.76", "99.78"));
    h.set_book(b);
    let clk = VirtualClock::new(T0 + 5_010);
    let fx_calls = Arc::new(AtomicUsize::new(0));
    let fx_calls_cb = Arc::clone(&fx_calls);
    let clk_cb = clk.clone();
    let step = step_tag(
        c.step_live(
            &clk,
            move |u, v, t| {
                if fx_calls_cb.fetch_add(1, Ordering::Relaxed) == 0 {
                    clk_cb.set_ms(T0 + 5_011);
                }
                fx(u, v, t)
            },
            |_| None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(step, "stale_hedge_valuation");
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), pre);
    assert!(p.position().is_zero() && h.position().is_zero());
}

#[tokio::test]
async fn virtual_clock_boundary_entry_ignores_host_wall_stall_but_fences_virtual_advance() {
    for (label, advance_ms, sleep_ms, expect_fresh) in [
        ("frozen_virtual_with_5ms_host_stall", 0_u64, 5_u64, true),
        ("virtual_advances_1ms_past_cap", 1_u64, 0_u64, false),
    ] {
        let primary = mk_spec(VenueKind::Arcus, "FLOOR-USD", 0.0, 2.25, 0);
        let hedge = mk_spec(VenueKind::TradeXyz, "xyz:FLOOR", 0.30, 0.90, 0);
        let mut cfg = mk_cfg(primary.clone(), hedge.clone(), false);
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.post_trade_refresh_lock = false;
        cfg.pair_id = format!("vclk_{label}");
        cfg.max_notional_usd = 60.0;
        cfg.max_total_notional_usd = 60.0;
        cfg.max_order_usd = 50.0;
        let clk = VirtualClock::new(T0 + 500);
        let p = SimVenuePort::new(primary, 500.0).unwrap();
        let h = SimVenuePort::new(hedge, 500.0).unwrap();
        let fill_ms = if advance_ms > 0 {
            T0 + 5_010 + advance_ms
        } else {
            0
        };
        let mut dp = TimedFillPort::new(p.clone(), &clk, 0, fill_ms, false);
        dp.submit_sleep_ms = sleep_ms;
        let dh = TimedFillPort::new(h.clone(), &clk, 0, 0, false);
        let mut c =
            PairBasisCoordinator::new(cfg, dp, dh, 1_000.0, utc_day_from_ms(T0), None).unwrap();
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        c.reconcile_from_venues(T0 + 250).await.unwrap();
        p.set_book(book(T0 + 400, "110.12", "110.14"));
        let mut a = book(T0 + 400, "110.01", "110.03");
        a.source_ms = T0 - 4_990;
        h.set_book(a);
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut b = book(T0 + 380, "100.00", "100.02");
        b.source_ms = T0 + 5_600;
        let swap_fx = |u: &str, v: &str, t: u64| {
            h.set_book(b.clone());
            fx(u, v, t)
        };
        let exit = c.step_live(&clk, swap_fx, |_| None).await.unwrap();
        assert_eq!(step_tag(exit), "exit", "{label}");
        b.receipt_ms = T0 + 650;
        p.set_book(book(T0 + 650, "100.00", "100.02"));
        h.set_book(b.clone());
        clk.set_ms(T0 + 650);
        c.step_live(&clk, fx, |_| None).await.unwrap();
        let pre = p.submitted_orders().len() + h.submitted_orders().len();
        b.receipt_ms = T0 + 5_010;
        p.set_book(book(T0 + 5_010, "99.76", "99.78"));
        h.set_book(b);
        clk.set_ms(T0 + 5_010);
        let step = step_tag(c.step_live(&clk, fx, |_| None).await.unwrap());
        let added = p.submitted_orders().len() + h.submitted_orders().len() - pre;
        assert_eq!(
            (step.as_str(), added, c.open_valuation_fresh_at(T0 + 5_010)),
            ("enter", 2, expect_fresh),
            "{label}"
        );
    }
}

#[tokio::test]
async fn fallback_unwind_with_supervised_pin_preserves_exact_source_heal_and_advances_fence() {
    let clk = VirtualClock::new(T0 + 500);
    let (mut c, p, h) = mk_timed_slot("NVDA", &clk, 520, 0, 760, None, true, false);
    p.set_position(Decimal::new(6, 1));
    h.set_position(Decimal::new(-6, 1));
    c.reconcile_from_venues(T0 + 250).await.unwrap();
    p.set_fast_terminal_push(true);
    h.set_fast_book_max_age_ms(Some(5_000));
    p.push_outcome(SimOrderOutcome::RestUntilCanceled {
        fill_on_cancel_ratio: Decimal::ONE,
    });
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
    h.push_outcome(SimOrderOutcome::FillFull);
    let mut a = book(T0 + 400, "100.00", "100.02");
    a.source_ms = T0 + 300;
    p.set_book(thin_primary(400, "100.03", "100.05"));
    h.set_book(a);
    let mut bk1 = book(T0 + 450, "100.70", "100.72");
    bk1.source_ms = T0 + 1_100;
    let out = c
        .step_live(
            &clk,
            |u, v, t| {
                h.set_book(bk1.clone());
                fx(u, v, t)
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted {
            kind: "exit",
            orphan_unwound,
            ..
        } if orphan_unwound == Decimal::new(1, 1)
    ));
    assert_eq!(clk.now_unix_ms(), T0 + 760);
    assert!(!c.open_valuation_fresh_at(T0 + 760));

    // Pre-fill re-poll of bk1 (rx=759 < 760) must NOT heal.
    clk.set_ms(T0 + 850);
    let mut pre_repoll = bk1.clone();
    pre_repoll.receipt_ms = T0 + 759;
    p.set_book(book(T0 + 850, "100.70", "100.72"));
    h.set_book(pre_repoll);
    c.step_live(&clk, fx, |_| None).await.unwrap();
    assert!(!c.open_valuation_fresh_at(T0 + 850));

    // Post-fill exact re-poll of bk1 (rx=860 >= 760) MUST still heal because fallback unwind on
    // Fresh decision book A preserved bk1's unverified_pinned_source!
    clk.set_ms(T0 + 860);
    let mut post_repoll = bk1;
    post_repoll.receipt_ms = T0 + 860;
    p.set_book(book(T0 + 860, "100.70", "100.72"));
    h.set_book(post_repoll);
    c.step_live(&clk, fx, |_| None).await.unwrap();
    assert!(c.open_valuation_fresh_at(T0 + 860));
}

#[tokio::test]
async fn leg2_and_fallback_unwind_evaluate_expiry_at_dispatch_ms_not_decision_ms() {
    // Carbon R3 P1-1 Traces A & B: hedge book `a` is fresh at decision now_ms=T0+500 (4_990ms)
    // but expires by Leg-1 completion post_leg1_ms=T0+550 (5_040ms > 5_000ms). Both direct Leg-2
    // fill and live_rec_book=None fallback unwind MUST fence post_fill_ms=T0+760!
    for fallback_unwind in [false, true] {
        for rx in [650_u64, 759, 780] {
            let clk = VirtualClock::new(T0 + 500);
            let mut a = book(T0 - 4_490, "100.70", "100.72");
            a.source_ms = T0 - 4_490;
            let (mut c, p, h) = mk_timed_slot(
                "NVDA",
                &clk,
                0,
                550,
                760,
                None,
                fallback_unwind,
                !fallback_unwind,
            );
            p.set_position(Decimal::new(4, 1));
            h.set_position(Decimal::new(-4, 1));
            c.reconcile_from_venues(T0 + 250).await.unwrap();
            p.set_book(thin_primary(400, "100.80", "100.82"));
            h.set_book(a);
            if fallback_unwind {
                h.push_outcome(SimOrderOutcome::Reject("miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);
            } else {
                h.push_outcome(SimOrderOutcome::FillFull);
            }
            let out = c.step_live(&clk, fx, |_| None).await.unwrap();
            assert!(matches!(
                out,
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
            ));
            assert_eq!(clk.now_unix_ms(), T0 + 760);
            clk.set_ms(T0 + 850);
            let mut q = book(T0 + rx, "100.00", "100.02");
            q.source_ms = T0 + 490;
            h.set_book(q);
            p.set_book(book(T0 + 850, "100.00", "100.02"));
            c.step_live(&clk, fx, |_| None).await.unwrap();
            let valid = c.open_valuation_fresh_at(T0 + 850);
            let mark = c.open_notional_usd();
            let (step, orders) = check_sibling(c, &clk, 40.05).await;
            let ctx = format!("fallback={fallback_unwind} rx={rx}");
            if rx < 760 {
                assert!(
                    !valid,
                    "{ctx}: pre-fill quote healed after dispatch-expired fill"
                );
                assert!(mark >= 20.144 - 1e-5, "{ctx}: mark={mark}");
                assert_eq!(orders, 0, "{ctx}: sibling breached cap ({step})");
                assert_eq!(step, "stale_open_position_valuation", "{ctx}");
            } else {
                assert!(valid, "{ctx}: post-fill quote must heal");
                assert_eq!(orders, 2, "{ctx}: post-fill quote blocked ({step})");
            }
        }
    }
}

#[path = "pair_basis_exit_repricing_tests.rs"]
mod exit_repricing;
