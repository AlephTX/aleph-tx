use super::*;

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
        Instant::now() - Duration::from_secs(42),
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
    delay_first_book_ms: u64,
    delayed: std::sync::atomic::AtomicBool,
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
            && self.delay_first_book_ms > 0
            && !self.sim.position().is_zero()
            && !self.delayed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            tokio::time::sleep(Duration::from_millis(self.delay_first_book_ms)).await;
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
    let shutdown = ShutdownLatch::new();
    let wire_order = Arc::new(Mutex::new(Vec::new()));
    let mut pairs = Vec::new();
    for (idx, (coord, p, h)) in build_38_slot_portfolio(Arc::default())
        .into_iter()
        .take(2)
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
        if idx == 0 {
            p.sim
                .push_outcome(SimOrderOutcome::Reject("post_only_reject".into()));
        }
        let mk = |sim, is_primary| FairnessLeg {
            sim,
            idx,
            is_primary,
            delay_first_book_ms: if idx == 1 && is_primary { 55 } else { 0 },
            delayed: std::sync::atomic::AtomicBool::new(false),
            wire_order: wire_order.clone(),
            shutdown_on_idx: 1,
            shutdown: shutdown.clone(),
        };
        pairs.push((cfg, mk(p.sim, true), mk(h.sim, false)));
    }
    let dir = std::env::temp_dir().join(format!("pb-fair-due-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 40,
        max_duration_secs: Some(3),
        ..Default::default()
    };
    let report = run_guarded_portfolio_loop_with_drain(
        "fair_due",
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
    assert_eq!(*wire_order.lock().unwrap(), vec![0, 1]);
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
            delay_first_book_ms: 0,
            delayed: std::sync::atomic::AtomicBool::new(false),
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
        poll_ms: 5,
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
