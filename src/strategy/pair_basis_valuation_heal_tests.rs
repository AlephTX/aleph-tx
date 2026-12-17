//! Permanent regressions for `review-93d7744e`:
//! - P1-1: Unverified post-fill hedge valuation blocks same-slot entry/scale-in (even when flat)
//!   and resets persistence while keeping sibling flat slots, exits, and unwinds unblocked, and
//!   sizing healed entries against retained conservative `last_mid.mid_px` floors.
//! - P1-2: Post-fill confirmation clock fences pre-fill cached frames across passive cancel-race,
//!   orphan unwind, and single-leg emergency reduce paths.
//! - P2: Expired same-source re-polls cannot heal valuation or borrow a prior quote's expiry
//!   window, including continuous same-instance transitions past the earlier deadline.

use super::*;
use crate::runtime::pair_basis_portfolio::{
    SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::runtime::venue_port::{VenueAccountState, VenueOrderReq, VenueOrderResult, VenuePort};
use aleph_domain::{Clock, VirtualClock};

#[derive(Clone)]
struct DelayedFillPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    cancel_ms: u64,
    fill_ms: u64,
    first_submit_advances: bool,
    fail_fetch_after_cancel: bool,
    swap_unwind_book: Option<NormalizedLegBook>,
}

impl DelayedFillPort {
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
        }
    }
}

#[async_trait::async_trait]
impl VenuePort for DelayedFillPort {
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
        if self.fill_ms != 0
            && (self.first_submit_advances || !self.sim.submitted_orders().is_empty())
        {
            self.clock.set_ms(self.fill_ms);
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

fn mk_heal_slot(
    name: &str,
    persist_ms: u64,
    refresh_lock: bool,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let primary = mk_spec(VenueKind::Arcus, &format!("{name}-USD"), 0.0, 2.25, 0);
    let hedge = mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}"), 0.30, 0.90, 0);
    let mut cfg = mk_cfg(primary.clone(), hedge.clone(), false);
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.persist_ms = persist_ms;
    cfg.post_trade_refresh_lock = refresh_lock;
    cfg.pair_id = format!("heal_{name}");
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
}

async fn run_sibling_entry<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    p1: &SimVenuePort,
    h1: &SimVenuePort,
    ts_ms: u64,
    cap_usd: f64,
) -> (PairStepOutcome, usize) {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    p1.set_book(book(ts_ms, "99.98", "100.00"));
    h1.set_book(book(ts_ms, "100.20", "100.22"));
    let s = SiblingBudgetSnapshot::capture(
        coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    let act = coords[1]
        .step_live_with_valuation(&VirtualClock::new(ts_ms), fx, |ts, v| {
            let (win, agg, _, _) = s.with_slot(v);
            portfolio_notional_entry_block_reason(win, ts, agg, 20.0, cap_usd, true, true)
        })
        .await
        .unwrap();
    (
        act,
        p1.submitted_orders().len() + h1.submitted_orders().len(),
    )
}

fn step_tag(out: PairStepOutcome) -> String {
    match out {
        PairStepOutcome::Hold { reason } => reason,
        PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
        PairStepOutcome::SingleLegReduced { .. } => "single_reduced".to_owned(),
        _ => "other".to_owned(),
    }
}

#[tokio::test]
async fn flat_slot_blocks_reopen_while_unverified_preserves_siblings_exits_and_healed_clip() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // 1. Full 12-case reopen matrix (all 8 pre-fill cached inputs blocked; 4 post-fill controls pass).
    for rx in [440_u64, 475, 550] {
        for persist in [0_u64, 250] {
            for (mode, bb, ba, hb, ha_px) in [
                ("near", "99.76", "99.78", "99.98", "100.00"),
                ("wide", "99.98", "100.00", "100.20", "100.22"),
            ] {
                let (mut c, p, h) = mk_heal_slot("NVDA", persist, true);
                p.set_position(Decimal::new(2, 1));
                h.set_position(Decimal::new(-2, 1));
                c.reconcile_from_venues(T0 + 250).await.unwrap();
                let mut pa = book(T0 + 400, "100.10", "100.12");
                pa.bid_sz = Decimal::new(2, 1);
                pa.bids[0].1 = pa.bid_sz;
                let mut ha = book(T0 + 400, "100.00", "100.02");
                ha.source_ms = T0 + 300;
                p.set_book(pa);
                h.set_book(ha);
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);
                let mut b = if mode == "near" {
                    book(T0 + 450, "100.00", "100.02")
                } else {
                    book(T0 + 380, "110.00", "110.02")
                };
                b.source_ms = T0 + 5_600;
                let out = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| {
                            h.set_book(b.clone());
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    out,
                    PairStepOutcome::PairedExecuted { kind: "exit", orphan_unwound, residual, .. }
                        if orphan_unwound > Decimal::ZERO && residual.is_zero()
                ));
                assert!(p.position().is_zero() && h.position().is_zero());
                // Flat slot MUST stay valid for sibling slots while blocking itself.
                assert_eq!(c.open_valuation_valid_window(), Some((0, u64::MAX)));

                let mut coords = [c];
                let prior = p.submitted_orders().len() + h.submitted_orders().len();
                let mut last_step = String::new();
                for dt in [600_u64, 850] {
                    let mut q = book(T0 + rx, hb, ha_px);
                    q.source_ms = T0 + 470;
                    p.set_book(book(T0 + dt, bb, ba));
                    h.set_book(q);
                    let s = SiblingBudgetSnapshot::capture(
                        &coords,
                        0,
                        coords[0].config().primary.venue.as_str(),
                        coords[0].config().hedge.venue.as_str(),
                    );
                    let res = coords[0]
                        .step_live_with_valuation(&VirtualClock::new(T0 + dt), fx, |ts, v| {
                            let (win, agg, _, _) = s.with_slot(v);
                            portfolio_notional_entry_block_reason(
                                win, ts, agg, 20.0, 20.0, true, true,
                            )
                        })
                        .await
                        .unwrap();
                    last_step = step_tag(res);
                    if persist == 0 {
                        break;
                    }
                }
                let orders = p.submitted_orders().len() + h.submitted_orders().len() - prior;
                if rx < 500 {
                    assert_eq!(
                        orders, 0,
                        "mode={mode} rx={rx} persist={persist} step={last_step}"
                    );
                    assert_eq!(last_step, "hedge_valuation_unverified");
                    assert!(p.position().is_zero());
                    if persist == 250 {
                        // Verify persistence was reset: first fresh tick at 900 arms, 1050 still arming, 1150 enters.
                        for (dt, want) in [
                            (900_u64, "persistence_arming"),
                            (1050, "persistence_waiting"),
                            (1150, "enter"),
                        ] {
                            p.set_book(book(T0 + dt, bb, ba));
                            h.set_book(book(T0 + dt, hb, ha_px));
                            let r = coords[0]
                                .step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                                .await
                                .unwrap();
                            assert_eq!(step_tag(r), want, "persist reset check dt={dt}");
                        }
                    }
                } else {
                    assert_eq!(
                        orders, 2,
                        "healthy +550 control must enter: mode={mode} persist={persist}"
                    );
                    assert!(coords[0].open_valuation_fresh_at(T0 + 850));
                    assert!(
                        coords[0].open_notional_usd() <= 20.0 + 1e-6,
                        "healthy reopen notional exceeded cap: {}",
                        coords[0].open_notional_usd()
                    );
                }
            }
        }
    }

    // 2. Flat unverified slot allows sibling entry; non-flat unverified slot blocks sibling while still allowing own exit.
    let (mut flat_slot, pf, hf) = mk_heal_slot("FLAT", 0, true);
    let (sib, ps, hs) = mk_heal_slot("SIB", 0, true);
    pf.set_position(Decimal::new(2, 1));
    hf.set_position(Decimal::new(-2, 1));
    flat_slot.reconcile_from_venues(T0 + 250).await.unwrap();
    pf.set_book(book(T0 + 400, "100.10", "100.12"));
    hf.set_book(book(T0 + 400, "100.00", "100.02"));
    hf.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    hf.push_outcome(SimOrderOutcome::FillFull);
    let mut b_skew = book(T0 + 380, "110.00", "110.02");
    b_skew.source_ms = T0 + 5_600;
    flat_slot
        .step_live(
            &VirtualClock::new(T0 + 500),
            |_, _, ts| {
                hf.set_book(b_skew.clone());
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(pf.position().is_zero());
    let mut coords = [flat_slot, sib];
    let (sib_out, sib_orders) = run_sibling_entry(&mut coords, &ps, &hs, T0 + 600, 20.0).await;
    assert_eq!(step_tag(sib_out), "enter");
    assert_eq!(sib_orders, 2);

    // 3. Exact same-source healing retains higher `last_mid.mid_px` (110.02 vs book mid 100.01) AND
    //    entry clip sizing MUST use that floor so re-entry with `post_trade_refresh_lock = false` stays <= $20.
    let (mut c_heal, ph, hh) = mk_heal_slot("FLOOR", 0, false);
    ph.set_position(Decimal::new(2, 1));
    hh.set_position(Decimal::new(-2, 1));
    c_heal.reconcile_from_venues(T0 + 250).await.unwrap();
    ph.set_book(book(T0 + 400, "110.12", "110.14"));
    let mut ha_hi = book(T0 + 400, "110.01", "110.03");
    ha_hi.source_ms = T0 + 300;
    hh.set_book(ha_hi);
    hh.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    hh.push_outcome(SimOrderOutcome::FillFull);
    let mut b_lo = book(T0 + 380, "100.00", "100.02");
    b_lo.source_ms = T0 + 5_600;
    c_heal
        .step_live(
            &VirtualClock::new(T0 + 500),
            |_, _, ts| {
                hh.set_book(b_lo.clone());
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(ph.position().is_zero());
    // Re-poll exact pinned `b_lo` at T0 + 650 (within skew & age); pinned_heal retains A's 110.02 mid.
    let mut repoll = b_lo.clone();
    repoll.receipt_ms = T0 + 650;
    ph.set_book(book(T0 + 650, "99.76", "99.78"));
    hh.set_book(repoll);
    let enter_out = c_heal
        .step_live(&VirtualClock::new(T0 + 650), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(step_tag(enter_out), "enter");
    assert!(c_heal.open_valuation_fresh_at(T0 + 650));
    assert!(
        c_heal.open_notional_usd() <= 20.0 + 1e-6,
        "healed entry bypassed retained valuation floor: qty={} notional={}",
        ph.position(),
        c_heal.open_notional_usd()
    );

    // 4. Unverified residual slot still permits normal convergence exit cleanly.
    let (mut c_ex, pe, he) = mk_heal_slot("EXITOK", 0, true);
    pe.set_position(Decimal::new(4, 1));
    he.set_position(Decimal::new(-4, 1));
    c_ex.reconcile_from_venues(T0 + 250).await.unwrap();
    let mut pe_a = book(T0 + 400, "100.10", "100.12");
    pe_a.bid_sz = Decimal::new(2, 1);
    pe_a.bids[0].1 = pe_a.bid_sz;
    pe.set_book(pe_a);
    let mut he_a = book(T0 + 400, "100.00", "100.02");
    he_a.source_ms = T0 + 300;
    he.set_book(he_a);
    he.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    he.push_outcome(SimOrderOutcome::FillFull);
    c_ex.step_live(
        &VirtualClock::new(T0 + 500),
        |_, _, ts| {
            he.set_book(b_skew.clone());
            Some(FxQuote::new(1.0, 1.0, ts))
        },
        |_| None,
    )
    .await
    .unwrap();
    assert_eq!(pe.position(), Decimal::new(2, 1));
    assert!(c_ex.open_valuation_valid_window().is_none());
    // Pre-fill cached quote keeps valuation unverified, yet exit on remaining 0.20 still executes!
    pe.set_book(book(T0 + 600, "100.20", "100.22"));
    let mut he_cached = book(T0 + 475, "100.00", "100.02");
    he_cached.source_ms = T0 + 470;
    he.set_book(he_cached);
    let ex2 = c_ex
        .step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
        .await
        .unwrap();
    assert_eq!(step_tag(ex2), "exit");
    assert!(pe.position().is_zero() && he.position().is_zero());
}

#[tokio::test]
async fn post_fill_confirmation_clock_fences_prefill_cached_frames_across_all_paths() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // 1. Full 96-case passive cancel-race + unwind fill-clock matrix.
    for path in ["passive", "unwind"] {
        for fast in [false, true] {
            for rx in [490_u64, 550, 649, 680, 749, 800] {
                for mode in ["fresh", "prefill_dup", "exact_pin", "skew"] {
                    let clk = VirtualClock::new(T0 + 500);
                    let mk = |name: &str, passive: bool| {
                        let a = mk_spec(VenueKind::Arcus, &format!("{name}-USD"), 0.0, 2.25, 0);
                        let b = mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}"), 0.30, 0.90, 0);
                        let mut cfg = mk_cfg(a.clone(), b.clone(), false);
                        cfg.pair_id = format!("delayed_{name}");
                        cfg.first_leg_override = Some(LegRole::Primary);
                        cfg.max_notional_usd = 60.0;
                        cfg.max_total_notional_usd = 60.0;
                        cfg.max_order_usd = if passive { 20.5 } else { 50.0 };
                        if passive {
                            cfg.slippage_bps = 90.0;
                            cfg.orphan_unwind_slippage_bps = 100.0;
                            if path == "passive" {
                                cfg.passive_exit_wait_ms = 500;
                            }
                            cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
                        }
                        let p = SimVenuePort::new(a, 500.0).unwrap();
                        let h = SimVenuePort::new(b, 500.0).unwrap();
                        let dp = DelayedFillPort::new(
                            p.clone(),
                            &clk,
                            if passive { T0 + 650 } else { 0 },
                            0,
                            false,
                        );
                        let dh = DelayedFillPort::new(
                            h.clone(),
                            &clk,
                            0,
                            if !passive {
                                0
                            } else if path == "passive" {
                                T0 + 750
                            } else {
                                T0 + 760
                            },
                            path == "passive",
                        );
                        let c = PairBasisCoordinator::new(
                            cfg,
                            dp,
                            dh,
                            1_000.0,
                            utc_day_from_ms(T0),
                            None,
                        )
                        .unwrap();
                        (c, p, h)
                    };
                    let (mut c, p, h) = mk("NVDA", true);
                    let (sib, p1, h1) = mk("AAPL", false);
                    p.set_position(Decimal::new(4, 1));
                    h.set_position(Decimal::new(-4, 1));
                    c.reconcile_from_venues(T0 + 250).await.unwrap();
                    if fast {
                        h.set_fast_book_max_age_ms(Some(5_000));
                    }
                    p.set_fast_terminal_push(true);
                    if path == "passive" {
                        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
                            fill_on_cancel_ratio: Decimal::ONE,
                        });
                    } else {
                        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                        h.push_outcome(SimOrderOutcome::FillFull);
                    }
                    let mut pa = book(T0 + 400, "100.03", "100.05");
                    pa.bid_sz = Decimal::new(2, 1);
                    pa.bids[0].1 = pa.bid_sz;
                    p.set_book(pa);
                    h.set_book(book(T0 + 400, "100.00", "100.02"));
                    let mut b = book(T0 + 9_900, "100.70", "100.72");
                    b.source_ms = T0 + 450;
                    if mode == "skew" {
                        b.receipt_ms = T0 + 450;
                        b.source_ms = T0 + 5_600;
                    }
                    let exit = c
                        .step_live(
                            &clk,
                            |_, _, ts| {
                                h.set_book(b.clone());
                                Some(FxQuote::new(1.0, 1.0, ts))
                            },
                            |_| None,
                        )
                        .await
                        .unwrap();
                    assert!(matches!(
                        exit,
                        PairStepOutcome::PairedExecuted { kind: "exit", second_avg_px: Some(px), .. }
                            if px == Decimal::new(10072, 2)
                    ));
                    assert!(c.open_valuation_valid_window().is_none());

                    clk.set_ms(T0 + 850);
                    let mut q = if mode == "exact_pin" {
                        b.clone()
                    } else {
                        book(T0 + rx, "100.00", "100.02")
                    };
                    q.receipt_ms = T0 + rx;
                    q.source_ms = T0
                        + match mode {
                            "prefill_dup" => 400,
                            "exact_pin" => 450,
                            _ => 460,
                        };
                    h.set_book(q);
                    p.set_book(book(T0 + 850, "100.00", "100.02"));
                    c.step_live(&clk, fx, |_| None).await.unwrap();
                    let valid = c.open_valuation_fresh_at(T0 + 850);
                    let mut coords = [c, sib];
                    let (act, orders) =
                        run_sibling_entry(&mut coords, &p1, &h1, T0 + 850, 40.05).await;
                    let ctx = format!(
                        "path={path} fast={fast} mode={mode} rx={rx} step={}",
                        step_tag(act)
                    );
                    if rx == 800 && matches!(mode, "fresh" | "skew") {
                        assert!(valid, "{ctx}");
                        assert_eq!(orders, 2, "{ctx}");
                    } else if rx == 800 && mode == "exact_pin" {
                        assert!(valid, "{ctx}");
                        assert_eq!(orders, 0, "cap must hold on healed exact_pin: {ctx}");
                    } else {
                        assert!(!valid, "pre-fill/dup frame healed prematurely: {ctx}");
                        assert_eq!(orders, 0, "{ctx}");
                    }
                }
            }
        }
    }

    // 2. Passive cancel-race fallback unwind (`live_rec_book.is_none() && reduce_only`) AND
    //    Carbon R8 P1-1 consecutive unverified fills with receipt regression (`bk1` -> `bk2`).
    for case in ["fallback_clock", "multi_pin_rx_regress"] {
        let clk = VirtualClock::new(T0 + 500);
        let a = mk_spec(VenueKind::Arcus, "FBK-USD", 0.0, 2.25, 0);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:FBK", 0.30, 0.90, 0);
        let mut cfg = mk_cfg(a.clone(), b.clone(), false);
        cfg.pair_id = format!("p2_{case}");
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.max_venue_clock_skew_ms = if case == "fallback_clock" { 5_000 } else { 250 };
        cfg.max_notional_usd = 100.0;
        cfg.max_total_notional_usd = 100.0;
        cfg.max_order_usd = 20.5;
        cfg.slippage_bps = 90.0;
        cfg.orphan_unwind_slippage_bps = 100.0;
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(5.0);
        let p_sim = SimVenuePort::new(a, 500.0).unwrap();
        let h_sim = SimVenuePort::new(b, 500.0).unwrap();
        let dp = DelayedFillPort::new(
            p_sim.clone(),
            &clk,
            T0 + if case == "fallback_clock" { 650 } else { 520 },
            0,
            false,
        );
        let mut dh = DelayedFillPort::new(
            h_sim.clone(),
            &clk,
            0,
            T0 + if case == "fallback_clock" { 760 } else { 530 },
            false,
        );
        let mut bk2 = book(T0 + 420, "100.00", "100.02");
        bk2.source_ms = T0 + 850;
        if case == "fallback_clock" {
            dh.fail_fetch_after_cancel = true;
            h_sim.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        } else {
            dh.swap_unwind_book = Some(bk2.clone());
            h_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
        }
        h_sim.push_outcome(SimOrderOutcome::FillFull);
        let mut c =
            PairBasisCoordinator::new(cfg, dp, dh, 1_000.0, utc_day_from_ms(T0), None).unwrap();
        p_sim.set_position(Decimal::new(6, 1));
        h_sim.set_position(Decimal::new(-6, 1));
        c.reconcile_from_venues(T0 + 250).await.unwrap();
        h_sim.set_fast_book_max_age_ms(Some(5_000));
        p_sim.set_fast_terminal_push(true);
        p_sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ONE,
        });
        let mut pa = book(T0 + 400, "100.03", "100.05");
        (pa.bid_sz, pa.bids[0].1) = (Decimal::new(2, 1), Decimal::new(2, 1));
        p_sim.set_book(pa);
        let mut ha = book(T0 + 400, "100.00", "100.02");
        ha.source_ms = T0 + 300;
        h_sim.set_book(ha);
        let mut bk1 = book(
            T0 + if case == "fallback_clock" { 9_900 } else { 450 },
            "100.70",
            "100.72",
        );
        bk1.source_ms = T0 + if case == "fallback_clock" { 450 } else { 800 };
        let out = c
            .step_live(
                &clk,
                |_, _, ts| {
                    h_sim.set_book(bk1.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", orphan_unwound, second_avg_px, .. }
                if orphan_unwound > Decimal::ZERO
                    && (case == "fallback_clock" || second_avg_px == Some(Decimal::new(10037, 2)))
        ));
        assert_eq!(p_sim.position(), Decimal::new(4, 1));
        assert_eq!(
            clk.now_unix_ms(),
            T0 + if case == "fallback_clock" { 760 } else { 530 }
        );
        assert!(c.open_valuation_valid_window().is_none());
        clk.set_ms(T0 + 850);
        p_sim.set_book(book(T0 + 850, "99.00", "99.02"));
        if case == "fallback_clock" {
            let mut pre_q = book(T0 + 600, "100.00", "100.02");
            pre_q.source_ms = T0 + 460;
            h_sim.set_book(pre_q);
            c.step_live(&clk, fx, |_| None).await.unwrap();
            assert!(!c.open_valuation_fresh_at(T0 + 850));
            let mut post_q = book(T0 + 800, "100.00", "100.02");
            post_q.source_ms = T0 + 470;
            h_sim.set_book(post_q);
            c.step_live(&clk, fx, |_| None).await.unwrap();
            assert!(c.open_valuation_fresh_at(T0 + 850));
        } else {
            // Re-poll `bk2` (src=850 > 800, rx=420 < 450): MUST NOT heal or drop 100.72 floor!
            let mut repoll = bk2.clone();
            repoll.receipt_ms = T0 + 850;
            h_sim.set_book(repoll);
            c.step_live(&clk, fx, |_| None).await.unwrap();
            assert!((c.open_notional_usd() - 0.40 * 100.72).abs() < 1e-6);
            assert!(c.open_valuation_valid_window().is_none());
        }
    }
}

#[tokio::test]
async fn expired_pinned_source_repoll_cannot_heal_or_borrow_prior_expiry_window() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    let setup_unverified = || async {
        let (mut c, p, h) = mk_heal_slot("NVDA", 0, true);
        p.set_position(Decimal::new(4, 1));
        h.set_position(Decimal::new(-4, 1));
        c.reconcile_from_venues(T0 + 250).await.unwrap();
        let mut pa = book(T0 + 400, "100.10", "100.12");
        pa.bid_sz = Decimal::new(2, 1);
        pa.bids[0].1 = pa.bid_sz;
        let mut ha = book(T0 + 400, "100.00", "100.02");
        ha.source_ms = T0 + 300;
        p.set_book(pa);
        h.set_book(ha);
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut b = book(T0 + 380, "110.00", "110.02");
        b.source_ms = T0 + 5_600;
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| {
                    h.set_book(b.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", orphan_unwound, residual, .. }
                if orphan_unwound > Decimal::ZERO && residual.is_zero()
        ));
        assert_eq!(p.position(), Decimal::new(2, 1));
        assert!(!c.open_valuation_fresh_at(T0 + 520));
        (c, p, h, b)
    };

    // 1. Full 15-case expiry matrix.
    for dt in [5_379_u64, 5_380, 5_381, 5_390, 5_401] {
        for mode in ["same", "conflict", "new"] {
            let (mut c, p, h, mut b) = setup_unverified().await;
            let (sib, p1, h1) = mk_heal_slot("AAPL", 0, true);
            let obs0 = c.metrics().valid_observations;
            b.receipt_ms = T0 + dt;
            if mode == "conflict" {
                b.bid_sz += Decimal::ONE;
                b.bids[0].1 = b.bid_sz;
            } else if mode == "new" {
                b.source_ms = T0 + dt + 300;
            }
            p.set_book(book(T0 + dt, "110.00", "110.02"));
            h.set_book(b);
            c.step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                .await
                .unwrap();
            let ok = c.open_valuation_fresh_at(T0 + dt);
            let mut coords = [c, sib];
            let (_, orders) = run_sibling_entry(&mut coords, &p1, &h1, T0 + dt, 60.0).await;
            let obs_added = coords[0].metrics().valid_observations - obs0;
            let expect_heal = mode == "new" || (mode == "same" && dt <= 5_380);
            assert_eq!(ok, expect_heal, "dt={dt} mode={mode}");
            assert_eq!(
                orders,
                if expect_heal { 2 } else { 0 },
                "dt={dt} mode={mode}"
            );
            if mode == "same" && dt > 5_380 {
                assert_eq!(
                    obs_added, 0,
                    "expired repoll must not add valid_observations"
                );
            }
        }
    }

    // 2. Continuous same-instance transition: heal at +5380 -> expires at +5381 (never borrows A's +5400).
    let (mut c, p, h, b) = setup_unverified().await;
    let mut b_5380 = b.clone();
    b_5380.receipt_ms = T0 + 5_380;
    p.set_book(book(T0 + 5_380, "110.00", "110.02"));
    h.set_book(b_5380);
    c.step_live(&VirtualClock::new(T0 + 5_380), fx, |_| None)
        .await
        .unwrap();
    assert!(c.open_valuation_fresh_at(T0 + 5_380));
    assert!((c.open_notional_usd() - 0.2 * 110.02).abs() < 1e-6);
    // 1 ms later on the SAME coordinator instance: expired even before re-polling!
    assert!(!c.open_valuation_fresh_at(T0 + 5_381));
    // Re-polling the same expired quote at +5381 MUST keep it expired and block siblings.
    let mut b_5381 = b.clone();
    b_5381.receipt_ms = T0 + 5_381;
    p.set_book(book(T0 + 5_381, "110.00", "110.02"));
    h.set_book(b_5381);
    c.step_live(&VirtualClock::new(T0 + 5_381), fx, |_| None)
        .await
        .unwrap();
    assert!(!c.open_valuation_fresh_at(T0 + 5_381));
    let (sib, p1, h1) = mk_heal_slot("AAPL2", 0, true);
    let mut coords = [c, sib];
    let (_, sib_orders) = run_sibling_entry(&mut coords, &p1, &h1, T0 + 5_381, 60.0).await;
    assert_eq!(sib_orders, 0);
    // Fresh post-expiry quote at +5385 clears the cap and restores validity.
    let mut b_fresh = book(T0 + 5_385, "110.00", "110.02");
    b_fresh.source_ms = T0 + 5_685;
    p.set_book(book(T0 + 5_385, "110.00", "110.02"));
    h.set_book(b_fresh);
    coords[0]
        .step_live(&VirtualClock::new(T0 + 5_385), fx, |_| None)
        .await
        .unwrap();
    assert!(coords[0].open_valuation_fresh_at(T0 + 5_385));
}
