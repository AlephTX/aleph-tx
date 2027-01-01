use super::*;

#[path = "pair_basis_portfolio_dms_tests.rs"]
mod dms;

#[path = "pair_basis_portfolio_stop_matrix_tests.rs"]
mod matrix;

#[tokio::test(start_paused = true)]
async fn shutdown_38_stalled_entropy_does_not_starve_unrelated_arcus_cancels() {
    let shared = Arc::new(SharedVenueFenceBook {
        blocked_cancel: Some("entropy"),
        ..Default::default()
    });
    let (mut coords, ports): (Vec<_>, Vec<_>) = build_38_slot_portfolio(shared)
        .into_iter()
        .map(|(c, p, h)| (c, (p.sim, h.sim)))
        .unzip();
    for (p, h) in &ports[..15] {
        p.set_position(d("0.10"));
        h.set_position(d("-0.10"));
    }
    let stop = reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0);
    tokio::pin!(stop);
    // A never-returning cancel on the first pair must not delay independent venues.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut stop)
            .await
            .is_err()
    );
    for (p, h) in &ports[15..] {
        assert_eq!(p.cancel_calls(), 1);
        assert_eq!(h.cancel_calls(), 1);
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    }
    let (reports, errors) = stop.await;
    assert_eq!(errors.len(), 15);
    for (p, h) in &ports[..15] {
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        assert_eq!((p.position(), h.position()), (d("0.10"), d("-0.10")));
    }
    for (idx, report) in reports.iter().enumerate() {
        assert_eq!(report.clean_shutdown_verified, idx >= 15);
    }
}

#[derive(Clone)]
struct HangingVenuePort {
    inner: FenceCoalescingPort,
    hang_venue: &'static str,
}

#[async_trait]
impl VenuePort for HangingVenuePort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        if self.spec().venue.as_str() == self.hang_venue {
            std::future::pending::<()>().await;
        }
        self.inner.fetch_account(now_ms).await
    }
    async fn fetch_account_since(&self, now_ms: u64, fence: Instant) -> Result<VenueAccountState> {
        if self.spec().venue.as_str() == self.hang_venue {
            std::future::pending::<()>().await;
        }
        self.inner.fetch_account_since(now_ms, fence).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        if self.spec().venue.as_str() == self.hang_venue {
            std::future::pending::<()>().await;
        }
        self.inner.cancel_all().await
    }
    async fn cancel_all_since(&self, now_ms: u64, fence: Instant) -> Result<usize> {
        if self.spec().venue.as_str() == self.hang_venue {
            std::future::pending::<()>().await;
        }
        self.inner.cancel_all_since(now_ms, fence).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.inner.submit_order(req).await
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_38_hung_entropy_cancel_and_account_still_flattens_arcus_xyz() {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let mut coords = Vec::new();
    let mut ports = Vec::new();
    for (base, p, h) in build_38_slot_portfolio(shared) {
        p.sim.set_position(d("0.10"));
        h.sim.set_position(d("-0.10"));
        ports.push((p.sim.clone(), h.sim.clone()));
        let wrap = |port| HangingVenuePort {
            inner: port,
            hang_venue: "entropy",
        };
        coords.push(
            PairBasisCoordinator::new(
                base.config().clone(),
                wrap(p),
                wrap(h),
                1000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap(),
        );
    }
    let (reports, errors) =
        reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 100).await;
    assert_eq!(errors.len(), 15);
    for (idx, (p, h)) in ports.iter().enumerate() {
        if idx < 15 {
            assert!(!reports[idx].clean_shutdown_verified);
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        } else {
            assert!(reports[idx].clean_shutdown_verified);
            assert_eq!(p.submitted_orders().len(), 1);
            assert_eq!(h.submitted_orders().len(), 1);
            assert!(p.position().is_zero() && h.position().is_zero());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_38_delayed_entry_after_sigterm_still_flattens_healthy_slots() {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let (mut coords, ports): (Vec<_>, Vec<_>) = build_38_slot_portfolio(shared)
        .into_iter()
        .map(|(c, p, h)| {
            p.sim.set_book(mk_book(T0 + 12_000, "100.00", "100.02"));
            h.sim.set_book(mk_book(T0 + 12_000, "100.00", "100.02"));
            p.sim.set_position(d("0.10"));
            h.sim.set_position(d("-0.10"));
            (c, (p.sim, h.sim))
        })
        .unzip();
    // Simulate a 12s in-flight main-loop stall after SIGTERM before entering shutdown.
    let sigterm_at = crate::strategy::pair_basis::ShutdownBudget::mono_now();
    tokio::time::advance(Duration::from_secs(12)).await;
    let (reports, errors) = reconcile::shutdown_and_verify_portfolio_since(
        &mut coords,
        None,
        || T0 + 12_100,
        sigterm_at,
        None,
    )
    .await;
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    for (idx, (p, h)) in ports.iter().enumerate() {
        assert!(
            reports[idx].clean_shutdown_verified,
            "slot {idx} failed clean shutdown after delayed SIGTERM entry"
        );
        assert_eq!(p.submitted_orders().len(), 1);
        assert_eq!(h.submitted_orders().len(), 1);
        assert!(p.position().is_zero() && h.position().is_zero());
    }
}

#[tokio::test]
async fn shutdown_38_slots_one_or_all_unknown_receipts_and_expired_window() {
    // Sweep both venue families, including the first Arcus order followed
    // by 22 healthy pairs that must still fit the shared proof allowance.
    for lost in [0..0, 0..38].into_iter().chain((0..38).map(|i| i..i + 1)) {
        let failures = lost.len();
        let shared = Arc::new(SharedVenueFenceBook::default());
        let mut coords = Vec::new();
        let mut sims = Vec::new();
        for (i, (c, p, h)) in build_38_slot_portfolio(shared.clone())
            .into_iter()
            .enumerate()
        {
            p.sim.set_position(d("0.10"));
            h.sim.set_position(d("-0.10"));
            if lost.contains(&i) {
                p.sim.push_outcome(SimOrderOutcome::UncertainTimeout);
            }
            coords.push(c);
            sims.push((p.sim, h.sim));
        }
        let started = Instant::now();
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 100).await;
        assert_eq!(errs.len(), failures);
        assert_eq!(
            reports.iter().filter(|r| r.clean_shutdown_verified).count(),
            38 - failures
        );
        for (i, (p, h)) in sims.iter().enumerate() {
            // Two entirely unresolved orders commit the full emergency proof
            // allowance. Further paired reductions must stop before leg one.
            let can_dispatch = failures != 38 || i < 2;
            assert_eq!(p.submitted_orders().len(), usize::from(can_dispatch));
            assert_eq!(h.submitted_orders().len(), usize::from(!lost.contains(&i)));
            assert_eq!(reports[i].clean_shutdown_verified, !lost.contains(&i));
            assert_eq!(p.position() + h.position(), Decimal::ZERO);
            if !can_dispatch {
                assert_eq!(p.position(), d("0.10"));
            }
        }
        assert_eq!(
            (shared.total_cancel_rounds(), shared.total_acct_rounds()),
            (6, 6)
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }
    let shared = Arc::new(SharedVenueFenceBook::default());
    let mut coords = Vec::new();
    for (c, p, h) in build_38_slot_portfolio(shared.clone()) {
        p.sim.set_position(d("0.10"));
        h.sim.set_position(d("-0.10"));
        coords.push(c)
    }
    let (_, errs) = reconcile::shutdown_and_verify_portfolio_since(
        &mut coords,
        None,
        || T0,
        Instant::now() - Duration::from_secs(82),
        None,
    )
    .await;
    assert_eq!(errs.len(), 38);
    assert_eq!(
        (shared.total_cancel_rounds(), shared.total_acct_rounds()),
        (0, 0)
    );
}

#[path = "pair_basis_portfolio_delay_tests.rs"]
mod delay;

#[tokio::test]
async fn shutdown_proof_budget_inherits_existing_cooldown_before_any_pair_write() {
    for blocked in ["arcus", "entropy"] {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let mut tele = telemetry::PortfolioTelemetry::from_env("shutdown_test", T0);
        tele.record_pair_error(blocked, "trade_xyz", "primary HTTP 429", T0);
        let (mut coords, ports): (Vec<_>, Vec<_>) = build_38_slot_portfolio(shared)
            .into_iter()
            .map(|(c, p, h)| {
                p.sim.set_position(d("0.1"));
                h.sim.set_position(d("-0.1"));
                (c, (p, h))
            })
            .unzip();
        let (reports, errs) = reconcile::shutdown_and_verify_portfolio_since(
            &mut coords,
            None,
            || T0 + 1,
            Instant::now(),
            Some(&tele),
        )
        .await;
        // Entropy shares its IP allowance with every other HL DEX. Arcus
        // throttling leaves 15 pure XYZ/Entropy slots usable.
        assert_eq!(errs.len(), if blocked == "arcus" { 23 } else { 38 });
        for (i, (p, h)) in ports.into_iter().enumerate() {
            let clean = blocked == "arcus" && i < 15;
            if blocked == "arcus" && i >= 15 || blocked == "entropy" && i < 15 {
                assert_eq!((p.sim.cancel_calls(), p.sim.account_queries()), (0, 0));
            }
            if blocked == "entropy" {
                assert_eq!((h.sim.cancel_calls(), h.sim.account_queries()), (0, 0));
            }
            assert_eq!(reports[i].clean_shutdown_verified, clean);
            assert_eq!(p.sim.submitted_orders().len(), usize::from(clean));
            assert_eq!(h.sim.submitted_orders().len(), usize::from(clean));
        }
    }
}

struct FairnessLeg {
    sim: SimVenuePort,
    idx: usize,
    is_primary: bool,
    book_delay_ms: u64,
    delays_left: Arc<AtomicUsize>,
    wire_order: Arc<Mutex<Vec<usize>>>,
    shutdown_on_idx: usize,
    shutdown: ShutdownLatch,
}

#[async_trait]
impl VenuePort for FairnessLeg {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        if self.is_primary
            && !self.shutdown.is_triggered()
            && self.book_delay_ms > 0
            && !self.sim.position().is_zero()
            && self
                .delays_left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(self.book_delay_ms)).await;
        }
        let mut b = self.sim.fetch_book(now).await?;
        b.source_ms = now;
        b.receipt_ms = now;
        Ok(b)
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        if self.sim.account_queries() == 1 {
            self.sim.set_position(if self.is_primary {
                d("0.15")
            } else {
                -d("0.15")
            });
        }
        self.sim.fetch_account(now).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.is_primary && !self.shutdown.is_triggered() {
            self.wire_order.lock().unwrap().push(self.idx);
            if self.idx == self.shutdown_on_idx {
                self.shutdown.trigger();
            }
        }
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn cancel_order(&self, id: &str, oid: Option<&str>) -> Result<()> {
        self.sim.cancel_order(id, oid).await
    }
    async fn query_order_terminal(
        &self,
        id: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.sim.query_order_terminal(id, oid).await
    }
}

#[tokio::test]
async fn reconcile_due_slot_retains_turn_after_local_cancel() -> Result<()> {
    run_due_slots(2, 1..2, 1, &[0, 1]).await
}

#[tokio::test]
async fn repeated_slow_held_slots_do_not_starve_healthy_exits() -> Result<()> {
    run_due_slots(2, 0..1, 3, &[1]).await?;
    run_due_slots(38, 0..3, 3, &[3]).await
}

#[test]
fn all_slow_slots_each_get_one_retry_per_pass() {
    let coords: Vec<_> = build_38_slot_portfolio(Arc::default())
        .into_iter()
        .map(|(c, _, _)| c)
        .collect();
    let mut pass = telemetry::SlotPass::new(coords.len());
    for _ in 0..2 {
        let mut visits = vec![0; coords.len()];
        while let Some(idx) = pass
            .order(&coords, T0, &mut fx_one)
            .into_iter()
            .find(|&i| !pass.visited(i))
        {
            assert!(visits[idx] < 2);
            if visits[idx] == 1 {
                assert!(!visits.contains(&0));
            }
            visits[idx] += 1;
            pass.visit(idx);
            pass.defer_once(idx);
        }
        assert_eq!(visits, vec![2; 38]);
        pass.reset();
    }
}

async fn run_due_slots(
    count: usize,
    slow: std::ops::Range<usize>,
    repeats: usize,
    expected: &[usize],
) -> Result<()> {
    let shutdown = ShutdownLatch::new();
    let wire_order = Arc::new(Mutex::new(Vec::new()));
    let delays: Vec<_> = (0..count)
        .map(|_| Arc::new(AtomicUsize::new(repeats)))
        .collect();
    let mut pairs = Vec::new();
    for (idx, (coord, p, h)) in build_38_slot_portfolio(Arc::default())
        .into_iter()
        .take(count)
        .enumerate()
    {
        let mut cfg = coord.config().clone();
        cfg.passive_exit_wait_ms = 500;
        p.sim.set_book(mk_book(
            T0,
            if idx == 0 { "100.015" } else { "100.005" },
            if idx == 0 { "100.035" } else { "100.025" },
        ));
        h.sim.set_book(mk_book(T0, "99.99", "100.00"));
        if expected.len() > 1 && idx == 0 {
            p.sim
                .push_outcome(SimOrderOutcome::Reject("post_only_reject".into()));
        }
        let mk = |sim, is_primary| FairnessLeg {
            sim,
            idx,
            is_primary,
            book_delay_ms: if is_primary && slow.contains(&idx) {
                200
            } else {
                0
            },
            delays_left: delays[idx].clone(),
            wire_order: wire_order.clone(),
            shutdown_on_idx: *expected.last().unwrap(),
            shutdown: shutdown.clone(),
        };
        pairs.push((cfg, mk(p.sim, true), mk(h.sim, false)));
    }
    let dir = std::env::temp_dir().join(format!("pb-fair-due-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        // Positions appear at the first sweep. Finish one flat pass and sleep
        // until then, so a partial second flat pass cannot skip a slow slot.
        poll_ms: 200,
        reconcile_interval_ms: 150,
        max_duration_secs: Some(5),
        ..Default::default()
    };
    let report = run_guarded_portfolio_loop_with_drain(
        "fair_due",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 5000.0,
            max_venue_margin_util: 0.9,
            max_venue_leverage: 2.0,
        },
        pairs,
        &opts,
        shutdown,
        ShutdownLatch::new(),
        fx_one,
    )
    .await;
    std::fs::remove_dir_all(dir)?;
    let report = report?;
    assert_eq!(report.stop_reason, "shutdown_signal");
    assert!(report.all_clean_shutdown_verified);
    assert_eq!(*wire_order.lock().unwrap(), expected);
    for idx in slow {
        assert_eq!(
            delays[idx].load(Ordering::SeqCst),
            repeats - 1,
            "slot {idx}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn urgent_reservice_preserves_visited_for_trailing_slots() -> Result<()> {
    let shutdown = ShutdownLatch::new();
    let wire_order = Arc::new(Mutex::new(Vec::new()));
    let mut pairs = Vec::new();
    for (idx, (coord, p, h)) in build_38_slot_portfolio(Arc::default())
        .into_iter()
        .take(3)
        .enumerate()
    {
        let mut cfg = coord.config().clone();
        cfg.passive_exit_wait_ms = 0;
        let bid = match idx {
            0 => "100.025",
            1 => "100.015",
            _ => "100.005",
        };
        let ask = match idx {
            0 => "100.045",
            1 => "100.035",
            _ => "100.025",
        };
        p.sim.set_book(mk_book(T0, bid, ask));
        h.sim.set_book(mk_book(T0, "99.99", "100.00"));
        if idx == 0 {
            p.sim
                .push_outcome(SimOrderOutcome::Reject("ioc_reject".into()));
        } else if idx == 1 {
            // Leg-1 fills on exit; hedge Leg-2 + unwind reject once -> urgent_reservice mid-pass.
            h.sim
                .push_outcome(SimOrderOutcome::Reject("leg2_reject".into()));
            h.sim
                .push_outcome(SimOrderOutcome::Reject("unwind_reject".into()));
        }
        let mk = |sim, is_primary| FairnessLeg {
            sim,
            idx,
            is_primary,
            book_delay_ms: 0,
            delays_left: Arc::new(AtomicUsize::new(1)),
            wire_order: wire_order.clone(),
            shutdown_on_idx: 2,
            shutdown: shutdown.clone(),
        };
        pairs.push((cfg, mk(p.sim, true), mk(h.sim, false)));
    }
    let dir = std::env::temp_dir().join(format!("pb-fair-urg-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        // Start the held pass at slot zero after the first account sweep.
        poll_ms: 100,
        reconcile_interval_ms: 50,
        max_duration_secs: Some(3),
        ..Default::default()
    };
    let report = run_guarded_portfolio_loop_with_drain(
        "fair_urg",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 500.0,
            max_venue_margin_util: 0.9,
            max_venue_leverage: 2.0,
        },
        pairs,
        &opts,
        shutdown,
        ShutdownLatch::new(),
        fx_one,
    )
    .await;
    std::fs::remove_dir_all(dir)?;
    let report = report?;
    assert_eq!(report.stop_reason, "shutdown_signal");
    assert!(report.all_clean_shutdown_verified);
    assert_eq!(*wire_order.lock().unwrap(), vec![0, 1, 2]);
    Ok(())
}

#[tokio::test]
async fn flat_shutdown_retries_final_sweep_after_initial_capped_timeout() {
    struct RetrySweepPort {
        sim: SimVenuePort,
        cancel_calls: Arc<AtomicUsize>,
        first_err: String,
    }
    #[async_trait]
    impl VenuePort for RetrySweepPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(ms).await
        }
        async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(ms).await
        }
        async fn fetch_account_since(&self, ms: u64, _f: Instant) -> Result<VenueAccountState> {
            self.sim.fetch_account(ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            if self.cancel_calls.fetch_add(1, Ordering::SeqCst) == 0 && !self.first_err.is_empty() {
                bail!("{}", self.first_err);
            }
            Ok(0)
        }
        async fn cancel_all_since(&self, _ms: u64, _f: Instant) -> Result<usize> {
            self.cancel_all().await
        }
    }

    for (primary_venue, first_err, expect_retry_ok) in [
        (VenueKind::Arcus, "shutdown round deadline", true),
        (VenueKind::Arcus, "HTTP 429 Too Many Requests", false),
        (VenueKind::Bulk, "HTTP 429 Too Many Requests", false),
    ] {
        use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
        let p_spec = test_spec(primary_venue, "NVDA-USD");
        let h_spec = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
        let p_calls = Arc::new(AtomicUsize::new(0));
        let h_calls = Arc::new(AtomicUsize::new(0));
        let p_port = RetrySweepPort {
            sim: SimVenuePort::new(p_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&p_calls),
            first_err: first_err.to_owned(),
        };
        let h_port = RetrySweepPort {
            sim: SimVenuePort::new(h_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&h_calls),
            first_err: String::new(),
        };
        let mut cfg = test_cfg("retry_flat_slot", p_spec, h_spec);
        cfg.dry_run = false;
        let coord = PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, 20_000, None).unwrap();
        let mut coords = vec![coord];
        let (reports, errs) = reconcile::shutdown_and_verify_portfolio_since(
            &mut coords,
            None,
            || T0 + 10,
            Instant::now(),
            None,
        )
        .await;
        assert_eq!(errs.is_empty(), expect_retry_ok, "err={first_err} {errs:?}");
        assert_eq!(reports[0].clean_shutdown_verified, expect_retry_ok);
        assert_eq!(
            p_calls.load(Ordering::SeqCst),
            if expect_retry_ok { 2 } else { 1 }
        );
    }

    // Mixed fault: Arcus hits 429 while unrelated HL hedge times out. Retrying HL must
    // NOT re-scan the rate-limited Arcus venue, and Arcus must remain unverified fail-closed.
    {
        use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
        let p_spec = test_spec(VenueKind::Arcus, "NVDA-USD");
        let h_spec = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
        let p_calls = Arc::new(AtomicUsize::new(0));
        let h_calls = Arc::new(AtomicUsize::new(0));
        let p_port = RetrySweepPort {
            sim: SimVenuePort::new(p_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&p_calls),
            first_err: "HTTP 429 Too Many Requests".to_owned(),
        };
        let h_port = RetrySweepPort {
            sim: SimVenuePort::new(h_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&h_calls),
            first_err: "shutdown round deadline".to_owned(),
        };
        let mut cfg = test_cfg("retry_mixed_429_timeout", p_spec, h_spec);
        cfg.dry_run = false;
        let coord = PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, 20_000, None).unwrap();
        let mut coords = vec![coord];
        let (reports, errs) = reconcile::shutdown_and_verify_portfolio_since(
            &mut coords,
            None,
            || T0 + 10,
            Instant::now(),
            None,
        )
        .await;
        assert_eq!(h_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            p_calls.load(Ordering::SeqCst),
            1,
            "unrelated HL timeout must not retry rate-limited Arcus venue"
        );
        assert!(!reports[0].clean_shutdown_verified);
        assert_eq!(errs.len(), 1);
    }

    // Entropy's immediate 429 precedes the first TradeXYZ poll. Even the
    // initial TradeXYZ request (and thus the injected timeout) must be skipped.
    {
        use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
        let p_spec = test_spec(VenueKind::Entropy, "io:NVDA");
        let h_spec = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
        let p_calls = Arc::new(AtomicUsize::new(0));
        let h_calls = Arc::new(AtomicUsize::new(0));
        let p_port = RetrySweepPort {
            sim: SimVenuePort::new(p_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&p_calls),
            first_err: "HTTP 429 Too Many Requests".to_owned(),
        };
        let h_port = RetrySweepPort {
            sim: SimVenuePort::new(h_spec.clone(), 500.0).unwrap(),
            cancel_calls: Arc::clone(&h_calls),
            first_err: "shutdown round deadline".to_owned(),
        };
        let mut cfg = test_cfg("retry_shared_hl_cooldown", p_spec, h_spec);
        cfg.dry_run = false;
        let coord = PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, 20_000, None).unwrap();
        let mut coords = vec![coord];
        let (reports, errs) = reconcile::shutdown_and_verify_portfolio_since(
            &mut coords,
            None,
            || T0 + 10,
            Instant::now(),
            None,
        )
        .await;
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            h_calls.load(Ordering::SeqCst),
            0,
            "Entropy 429 bars a later initial TradeXYZ cancel as well as its retry"
        );
        assert!(!reports[0].clean_shutdown_verified);
        assert_eq!(errs.len(), 1);
    }
}

#[path = "pair_basis_portfolio_stop_fence_tests.rs"]
mod fences;

#[path = "pair_basis_portfolio_interrupt_tests.rs"]
mod interrupt;
