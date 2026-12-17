//! Permanent offline regressions for:
//! - `reduce_only` Exit Leg-2 fresh-book protective repricing (admission-before-pricing +
//!   bounded async fallback + zero-REST SHM fast path + unchanged `!reduce_only` entries).
//! - Single-snapshot sudden-imbalance uncached verification and post-RTT reconcile timestamping.

use super::*;
use crate::strategy::pair_basis::exec::metrics::{LegQuoteOrder, observe_supervised_leg_book};
use crate::strategy::pair_basis::protective_unwind_price;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[derive(Clone)]
struct StallingBookPort {
    sim: SimVenuePort,
    stall_ms: u64,
}

#[async_trait::async_trait]
impl VenuePort for StallingBookPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
        tokio::time::sleep(Duration::from_millis(self.stall_ms)).await;
        self.sim.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> anyhow::Result<VenueAccountState> {
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> anyhow::Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> anyhow::Result<usize> {
        self.sim.cancel_all().await
    }
}

#[derive(Clone)]
struct GlitchAccountPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    rtt_ms: u64,
    first_read_glitch_qty: Decimal,
    confirm_error: bool,
    confirm_qty: Decimal,
    glitched: Arc<AtomicBool>,
    since_calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl VenuePort for GlitchAccountPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
        self.sim.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> anyhow::Result<VenueAccountState> {
        if self.rtt_ms > 0 {
            self.clock.set_ms(self.clock.now_unix_ms() + self.rtt_ms);
        }
        let mut acct = self.sim.fetch_account(now_ms).await?;
        if !self.glitched.swap(true, Ordering::SeqCst) {
            acct.position_qty = self.first_read_glitch_qty;
        }
        Ok(acct)
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: std::time::Instant,
    ) -> anyhow::Result<VenueAccountState> {
        anyhow::ensure!(std::time::Instant::now() >= min_fresh_at);
        self.since_calls.fetch_add(1, Ordering::SeqCst);
        if self.rtt_ms > 0 {
            self.clock.set_ms(self.clock.now_unix_ms() + self.rtt_ms);
        }
        if self.confirm_error {
            anyhow::bail!("HTTP status server error (500 Internal Server Error)");
        }
        let mut acct = self.sim.fetch_account(now_ms).await?;
        acct.position_qty = self.confirm_qty;
        Ok(acct)
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> anyhow::Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> anyhow::Result<usize> {
        self.sim.cancel_all().await
    }
}

#[tokio::test]
async fn reduce_only_exit_leg2_reprices_on_post_leg1_move_without_orphan_unwind() {
    for first_leg in [LegRole::Primary, LegRole::Hedge] {
        let a = mk_spec(VenueKind::Arcus, "AVGO-USD", 0.0, 2.25, 0);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:AVGO", 0.30, 0.90, 0);
        let mut cfg = mk_cfg(a.clone(), b.clone(), false);
        cfg.first_leg_override = Some(first_leg);
        cfg.slippage_bps = 8.0;
        cfg.orphan_unwind_slippage_bps = 25.0;
        cfg.max_order_usd = 50.0;
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(b, 500.0).unwrap();
        p.set_fast_book_max_age_ms(Some(5_000));
        h.set_fast_book_max_age_ms(Some(5_000));
        // Short Primary (-0.20) / Long Hedge (+0.20) -> Exit buys Primary, sells Hedge.
        let q = Decimal::new(2, 1);
        p.set_position(-q);
        h.set_position(q);
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 500.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 200).await.unwrap();
        // Decision-time books at T0+400 trigger convergence exit (Buy Primary @ 100.00, Sell Hedge @ 100.06).
        p.set_book(book(T0 + 400, "99.98", "100.00"));
        h.set_book(book(T0 + 400, "100.06", "100.08"));
        // Post-Leg-1 adversarial +12 bp move on second_leg (exceeds stale 8 bp, within fresh 25 bp).
        let moved_second = match first_leg {
            LegRole::Primary => book(T0 + 450, "99.92", "99.94"), // Hedge bid dropped -14 bp
            LegRole::Hedge => book(T0 + 450, "100.10", "100.12"), // Primary ask jumped +12 bp
        };
        let (second_port, second_buy) = match first_leg {
            LegRole::Primary => (&h, false),
            LegRole::Hedge => (&p, true),
        };
        let moved_clone = moved_second.clone();
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| {
                    // Swap second_leg book after decision books are read (simulates move during Leg-1 RTT).
                    second_port.set_book(moved_clone.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        match out {
            PairStepOutcome::PairedExecuted {
                kind,
                orphan_unwound,
                residual,
                first_filled,
                second_filled,
                ..
            } => {
                assert_eq!(kind, "exit");
                assert_eq!(first_filled, q);
                assert_eq!(second_filled, q);
                assert_eq!(orphan_unwound, Decimal::ZERO);
                assert_eq!(residual, Decimal::ZERO);
            }
            other => panic!("expected PairedExecuted exit, got {other:?}"),
        }
        assert_eq!(c.metrics().orphan_unwinds, 0);
        assert!(p.position().is_zero() && h.position().is_zero());
        let expected_px = protective_unwind_price(&moved_second, second_buy, 25.0).unwrap();
        assert_eq!(second_port.submitted_orders().len(), 1);
        assert_eq!(second_port.submitted_orders()[0].limit_price, expected_px);
        // 1 initial step_live fetch + 0 async REST fallback calls on SHM fast path.
        assert_eq!(second_port.book_queries(), 1);
    }
}

#[tokio::test]
async fn reduce_only_exit_leg2_enforces_admission_before_pricing_across_48_case_matrix() {
    let now = T0 + 600;
    for leg in [LegRole::Primary, LegRole::Hedge] {
        for fast in [false, true] {
            for buy in [false, true] {
                for case in [
                    "source_regressed",
                    "same_source_conflict",
                    "expired",
                    "future",
                    "receipt_skew",
                    "valid",
                ] {
                    let clk = VirtualClock::new(now);
                    let (mut c, p, h) = mk_timed_slot("NVDA", &clk, 0, 0, 0, None, false, true);
                    let supervised = book(T0 + 500, "99.98", "100.00");
                    let sup_ord = observe_supervised_leg_book(
                        &mut c.core,
                        &mut c.book_order,
                        leg,
                        T0 + 500,
                        &supervised,
                    );
                    assert!(matches!(sup_ord, LegQuoteOrder::Fresh { .. }));
                    let (bid, ask) = if buy {
                        ("119.98", "120.00")
                    } else {
                        ("80.00", "80.02")
                    };
                    let mut incoming = if case == "valid" {
                        book(now, "99.99", "100.01")
                    } else {
                        book(now, bid, ask)
                    };
                    match case {
                        "source_regressed" => incoming.source_ms = T0 + 490,
                        "same_source_conflict" => incoming.source_ms = T0 + 500,
                        "expired" => {
                            incoming.source_ms = now - 5_001;
                            incoming.receipt_ms = now - 5_001;
                        }
                        "future" => incoming.source_ms = now + 5_001,
                        "receipt_skew" => {
                            incoming.receipt_ms = T0 + 450;
                            incoming.source_ms = T0 + 5_500; // +5_050ms ahead of receipt_ms (> 5_000)
                        }
                        "valid" => {}
                        _ => unreachable!(),
                    }
                    let sim = match leg {
                        LegRole::Primary => &p,
                        LegRole::Hedge => &h,
                    };
                    if fast {
                        sim.set_fast_book_max_age_ms(Some(10_000));
                    }
                    sim.set_book(incoming.clone());
                    let sup_tuple = (supervised.clone(), sup_ord, T0 + 500);
                    let rep = c
                        .resolve_reduce_only_leg2_repricing(
                            leg,
                            buy,
                            now,
                            now,
                            &|| now,
                            Some(&sup_tuple),
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        sim.book_queries(),
                        usize::from(!fast),
                        "fast={fast} case={case}"
                    );
                    let slip = c.config().orphan_unwind_slippage_bps;
                    match case {
                        "valid" => {
                            assert!(rep.live_admitted, "{case}");
                            assert!(!rep.sup_admitted, "{case}");
                            assert_eq!(
                                rep.repriced_px,
                                Some(protective_unwind_price(&incoming, buy, slip).unwrap())
                            );
                        }
                        "same_source_conflict" => {
                            assert!(!rep.live_admitted, "{case}");
                            assert!(!rep.sup_admitted, "{case}");
                            assert_eq!(rep.repriced_px, None, "conflict must reject both");
                        }
                        _ => {
                            assert!(!rep.live_admitted, "{case}");
                            assert!(rep.sup_admitted, "{case} should fall back to supervised");
                            assert_eq!(
                                rep.repriced_px,
                                Some(protective_unwind_price(&supervised, buy, slip).unwrap()),
                                "poisoned {case} book must never reach protective_unwind_price"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn reduce_only_exit_leg2_bounded_async_fetch_timeout_returns_none_promptly() {
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(a.clone(), b.clone(), false);
    let p = StallingBookPort {
        sim: SimVenuePort::new(a, 500.0).unwrap(),
        stall_ms: 400,
    };
    let h = StallingBookPort {
        sim: SimVenuePort::new(b, 500.0).unwrap(),
        stall_ms: 400,
    };
    p.sim.set_book(book(T0 + 500, "100.00", "100.02"));
    h.sim.set_book(book(T0 + 500, "100.00", "100.02"));
    let c = PairBasisCoordinator::new(cfg, p, h, 500.0, utc_day_from_ms(T0), None).unwrap();
    let started = std::time::Instant::now();
    let got = c
        .fetch_fresh_leg_book_for_unwind_bounded(
            LegRole::Hedge,
            T0 + 500,
            Duration::from_millis(20),
        )
        .await;
    assert!(got.is_none());
    assert!(started.elapsed() < Duration::from_millis(200));
}

#[tokio::test]
async fn reconcile_confirms_sudden_imbalance_with_uncached_read_and_post_rtt_timestamp() {
    let a = mk_spec(VenueKind::Arcus, "AVGO-USD", 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:AVGO", 0.30, 0.90, 0);
    let q = Decimal::new(5, 2);

    // Case A: Single-snapshot Arcus glitch (returns 0 once, then confirms true -0.05) -> NO false ADL!
    // Case B: Single-snapshot glitch followed by HTTP 500 on confirmation -> transient Err, NO false ADL!
    // Case C: Real ADL (confirmed 0 after 250ms RTT) -> timestamped AFTER RTT so 200ms SLA is intact!
    for (label, confirm_error, confirm_qty) in [
        ("transient_glitch_heals", false, -q),
        ("glitch_then_500", true, Decimal::ZERO),
        ("real_adl_post_rtt", false, Decimal::ZERO),
    ] {
        let clk = VirtualClock::new(T0 + 1_000);
        let p_sim = SimVenuePort::new(a.clone(), 200.0).unwrap();
        let h_sim = SimVenuePort::new(b.clone(), 200.0).unwrap();
        p_sim.set_position(-q);
        h_sim.set_position(q);
        let since_calls = Arc::new(AtomicUsize::new(0));
        let p = GlitchAccountPort {
            sim: p_sim,
            clock: clk.clone(),
            rtt_ms: 130,
            first_read_glitch_qty: Decimal::ZERO,
            confirm_error,
            confirm_qty,
            glitched: Arc::new(AtomicBool::new(false)),
            since_calls: Arc::clone(&since_calls),
        };
        let mut c = PairBasisCoordinator::new(
            mk_cfg(a.clone(), b.clone(), false),
            p,
            h_sim,
            400.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        c.core.reconcile_positions(-q, q, T0, T0, T0);
        let res = c.reconcile_from_venues_sampled(|| clk.now_unix_ms()).await;
        assert_eq!(since_calls.load(Ordering::SeqCst), 1, "{label}");
        match label {
            "transient_glitch_heals" => {
                let (pa, ha) = res.unwrap();
                assert_eq!(pa.position_qty, -q);
                assert_eq!(ha.position_qty, q);
                assert_eq!(c.core().unplanned_residual_since_ms(), None);
                assert!(!c.is_halted());
            }
            "glitch_then_500" => {
                assert!(res.is_err());
                assert_eq!(c.core().inv_primary(), -q);
                assert_eq!(c.core().unplanned_residual_since_ms(), None);
                assert!(!c.is_halted());
            }
            "real_adl_post_rtt" => {
                res.unwrap();
                // Two 130ms reads advanced clock from T0+1_000 -> T0+1_260; timer MUST start at T0+1_260!
                assert_eq!(c.core().unplanned_residual_since_ms(), Some(T0 + 1_260));
                assert!(matches!(
                    c.core().evaluate_adl_delta(T0 + 1_270).unwrap(),
                    crate::strategy::tail_risk::AdlDeltaAction::EmergencyReduceLeg { .. }
                ));
            }
            _ => unreachable!(),
        }
    }
}
