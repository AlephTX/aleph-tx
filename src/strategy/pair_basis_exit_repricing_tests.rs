//! Permanent offline regressions for:
//! - `reduce_only` Exit Leg-2 fresh-book protective repricing (admission-before-pricing +
//!   bounded async fallback + zero-REST SHM fast path + unchanged `!reduce_only` entries).
//! - Single-snapshot sudden-imbalance uncached verification and post-RTT reconcile timestamping.

use super::*;
use crate::runtime::venue_port::{VenueAccountState, VenueOrderReq, VenueOrderResult, VenuePort};
use crate::strategy::pair_basis::exec::metrics::{LegQuoteOrder, observe_supervised_leg_book};
use crate::strategy::pair_basis::protective_unwind_price;
use aleph_domain::Clock;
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
        let (first_port, second_port, second_buy) = match first_leg {
            LegRole::Primary => (&p, &h, false),
            LegRole::Hedge => (&h, &p, true),
        };
        let second_c = second_port.clone();
        let moved_clone = moved_second.clone();
        // Swap second_leg book immediately after Leg-1 submits (simulates move during Leg-1 RTT).
        first_port.on_next_submit(move || second_c.set_book(moved_clone));
        let out = c
            .step_live(
                &VirtualClock::new(T0 + 500),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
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
                assert!(c.has_pending_position_confirmation());
                assert!(c.open_valuation_valid_window().is_none());
                assert!(!c.is_halted());
            }
            "real_adl_post_rtt" => {
                res.unwrap();
                // Two 130ms reads advanced clock from T0+1_000 -> T0+1_260; timer MUST start at T0+1_260!
                assert!(!c.has_pending_position_confirmation());
                assert_eq!(c.core().unplanned_residual_since_ms(), Some(T0 + 1_260));
                assert_eq!(c.confirmed_unplanned_residual_since_ms(), Some(T0 + 1_260));
                assert!(matches!(
                    c.core().evaluate_adl_delta(T0 + 1_270).unwrap(),
                    crate::strategy::tail_risk::AdlDeltaAction::EmergencyReduceLeg { .. }
                ));
            }
            _ => unreachable!(),
        }
    }
}

#[derive(Clone)]
struct ToggleConfirmPort {
    sim: SimVenuePort,
    clock: VirtualClock,
    rtt_ms: u64,
    first_read_glitch_qty: Decimal,
    glitched: Arc<AtomicBool>,
    fail_confirm: Arc<AtomicBool>,
    confirm_qty: Arc<std::sync::Mutex<Decimal>>,
    since_calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl VenuePort for ToggleConfirmPort {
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
        if self.fail_confirm.load(Ordering::SeqCst) {
            anyhow::bail!("HTTP status server error (500 Internal Server Error)");
        }
        let mut acct = self.sim.fetch_account(now_ms).await?;
        acct.position_qty = *self.confirm_qty.lock().unwrap();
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
async fn failed_adl_confirmation_blocks_entries_through_repeated_errors_until_uncached_recovery() {
    for real_residual in [false, true] {
        for first_leg in [LegRole::Primary, LegRole::Hedge] {
            let a = mk_spec(VenueKind::Arcus, "SYNTH-USD", 0.0, 2.25, 0);
            let b = mk_spec(VenueKind::TradeXyz, "xyz:SYNTH", 0.30, 0.90, 0);
            let mut cfg = mk_cfg(a.clone(), b.clone(), false);
            cfg.first_leg_override = Some(first_leg);
            cfg.max_order_usd = 30.0;
            let clk = VirtualClock::new(T0 + 1_000);
            let p_sim = SimVenuePort::new(a, 500.0).unwrap();
            let h_sim = SimVenuePort::new(b, 500.0).unwrap();
            let q = Decimal::new(5, 2);
            let actual_pos = if real_residual { -q } else { Decimal::ZERO };
            p_sim.set_position(actual_pos);
            let fail_confirm = Arc::new(AtomicBool::new(true));
            let since_calls = Arc::new(AtomicUsize::new(0));
            let p = ToggleConfirmPort {
                sim: p_sim.clone(),
                clock: clk.clone(),
                rtt_ms: 130,
                first_read_glitch_qty: -q,
                glitched: Arc::new(AtomicBool::new(false)),
                fail_confirm: Arc::clone(&fail_confirm),
                confirm_qty: Arc::new(std::sync::Mutex::new(actual_pos)),
                since_calls: Arc::clone(&since_calls),
            };
            let mut c = PairBasisCoordinator::new(
                cfg,
                p,
                h_sim.clone(),
                1_000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            c.core
                .reconcile_positions(Decimal::ZERO, Decimal::ZERO, T0, T0, T0);

            // 1. First confirmation failure sets pending gate without false ADL.
            assert!(
                c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
                    .await
                    .is_err()
            );
            assert_eq!(since_calls.load(Ordering::SeqCst), 1);
            assert!(c.has_pending_position_confirmation());
            assert!(c.open_valuation_valid_window().is_none());
            assert_eq!(c.core().unplanned_residual_since_ms(), None);
            assert!(c.confirmed_unplanned_residual_since_ms().is_none());
            assert!(!c.is_halted());

            // 2. Even after a 250ms venue cooldown elapses, entries MUST remain blocked.
            let retry_not_before = clk.now_unix_ms() + 250;
            clk.set_ms(retry_not_before + 500);
            let now = clk.now_unix_ms();
            p_sim.set_book(book(now, "100.50", "100.52"));
            h_sim.set_book(book(now, "100.00", "100.02"));
            let out = c
                .step_live(
                    &clk,
                    |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                    |ts| (ts < retry_not_before).then_some("venue_cooldown"),
                )
                .await
                .unwrap();
            assert!(
                matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pending_position_confirmation"),
                "expected pending_position_confirmation hold, got {out:?}"
            );
            assert_eq!(
                p_sim.submitted_orders().len() + h_sim.submitted_orders().len(),
                0
            );
            assert_eq!(since_calls.load(Ordering::SeqCst), 1);

            // 3. Consecutive confirmation 500 preserves pending gate and uses uncached fetch_account_since.
            assert!(
                c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
                    .await
                    .is_err()
            );
            assert_eq!(since_calls.load(Ordering::SeqCst), 2);
            assert!(c.has_pending_position_confirmation());
            assert_eq!(c.core().unplanned_residual_since_ms(), None);
            assert!(!c.is_halted());

            // 4. Subsequent uncached confirmation succeeds -> clears pending gate and routes cleanly.
            fail_confirm.store(false, Ordering::SeqCst);
            let before_recover = clk.now_unix_ms();
            c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
                .await
                .unwrap();
            assert_eq!(since_calls.load(Ordering::SeqCst), 3);
            assert!(!c.has_pending_position_confirmation());
            let post_recover = clk.now_unix_ms();
            assert_eq!(post_recover, before_recover + 130);

            clk.set_ms(post_recover + 20);
            let step_now = clk.now_unix_ms();
            p_sim.set_book(book(step_now, "100.50", "100.52"));
            h_sim.set_book(book(step_now, "100.00", "100.02"));
            if real_residual {
                assert_eq!(
                    c.confirmed_unplanned_residual_since_ms(),
                    Some(post_recover)
                );
                let out = c
                    .step_live(&clk, |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)), |_| None)
                    .await
                    .unwrap();
                assert!(
                    matches!(
                        out,
                        PairStepOutcome::SingleLegReduced {
                            leg: LegRole::Primary,
                            filled
                        } if filled == q
                    ),
                    "confirmed real residual must execute emergency reduce, got {out:?}"
                );
                assert!(p_sim.position().is_zero() && h_sim.position().is_zero());
            } else {
                assert_eq!(c.core().unplanned_residual_since_ms(), None);
                assert_eq!(c.open_valuation_valid_window(), Some((0, u64::MAX)));
                let out = c
                    .step_live(&clk, |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)), |_| None)
                    .await
                    .unwrap();
                assert!(
                    matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
                    "balanced recovery must re-enable normal entries, got {out:?}"
                );
                assert_eq!(
                    p_sim.submitted_orders().len() + h_sim.submitted_orders().len(),
                    2
                );
            }
        }
    }
}

#[tokio::test]
async fn pending_position_confirmation_allows_trusted_reduce_only_exit_but_blocks_scale_in() {
    let a = mk_spec(VenueKind::Arcus, "AVGO-USD", 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:AVGO", 0.30, 0.90, 0);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false);
    cfg.max_order_usd = 50.0;
    cfg.max_notional_usd = 50.0;
    cfg.max_total_notional_usd = 50.0;
    cfg.clip_usd = 20.0;
    let clk = VirtualClock::new(T0 + 1_000);
    let p_sim = SimVenuePort::new(a, 500.0).unwrap();
    let h_sim = SimVenuePort::new(b, 500.0).unwrap();
    let q = Decimal::new(5, 2);
    p_sim.set_position(-q);
    h_sim.set_position(q);
    let fail_confirm = Arc::new(AtomicBool::new(true));
    let confirm_qty = Arc::new(std::sync::Mutex::new(-q));
    let since_calls = Arc::new(AtomicUsize::new(0));
    let p = ToggleConfirmPort {
        sim: p_sim.clone(),
        clock: clk.clone(),
        rtt_ms: 50,
        first_read_glitch_qty: Decimal::ZERO,
        glitched: Arc::new(AtomicBool::new(false)),
        fail_confirm: Arc::clone(&fail_confirm),
        confirm_qty: Arc::clone(&confirm_qty),
        since_calls: Arc::clone(&since_calls),
    };
    let mut c =
        PairBasisCoordinator::new(cfg, p, h_sim.clone(), 500.0, utc_day_from_ms(T0), None).unwrap();
    c.core.reconcile_positions(-q, q, T0, T0, T0);
    assert!(
        c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
            .await
            .is_err()
    );
    assert!(c.has_pending_position_confirmation());
    assert_eq!(c.core().unplanned_residual_since_ms(), None);

    // Scale-in opportunity MUST be blocked while confirmation is pending.
    let t1 = clk.now_unix_ms() + 500;
    clk.set_ms(t1);
    p_sim.set_book(book(t1, "100.50", "100.52"));
    h_sim.set_book(book(t1, "100.00", "100.02"));
    let out = c
        .step_live(&clk, |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)), |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pending_position_confirmation"),
        "scale-in must be blocked while confirmation is pending, got {out:?}"
    );
    assert_eq!(p_sim.submitted_orders().len(), 0);

    // Convergence exit (reduce_only) on known balanced inventory MUST still be permitted.
    let t2 = t1 + 100;
    clk.set_ms(t2);
    p_sim.set_book(book(t2, "99.98", "100.00"));
    h_sim.set_book(book(t2, "100.06", "100.08"));
    let out = c
        .step_live(&clk, |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)), |_| None)
        .await
        .unwrap();
    assert!(
        matches!(out, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "trusted reduce-only exit must remain enabled while confirmation is pending, got {out:?}"
    );
    assert!(p_sim.position().is_zero() && h_sim.position().is_zero());
    // Pending confirmation remains armed until authoritative uncached reconcile succeeds.
    assert!(c.has_pending_position_confirmation());
    *confirm_qty.lock().unwrap() = Decimal::ZERO;
    fail_confirm.store(false, Ordering::SeqCst);
    c.reconcile_from_venues_sampled(|| clk.now_unix_ms())
        .await
        .unwrap();
    assert!(!c.has_pending_position_confirmation());
}
