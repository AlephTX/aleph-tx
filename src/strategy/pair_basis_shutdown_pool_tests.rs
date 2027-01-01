//! No exchange, signer, journal or live clock needed.
use super::*;
use crate::runtime::venue_port::ShutdownOrderPool;
use crate::strategy::pair_basis::ShutdownBudget;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct Metered {
    sim: SimVenuePort,
    probes: AtomicUsize,
    fault: &'static str,
}

#[async_trait]
impl VenuePort for Metered {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    fn requires_shutdown_journal(&self) -> bool {
        self.fault == "live_no_pool" && self.spec().venue == VenueKind::Arcus
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now).await
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        let mut state = self.sim.fetch_account(now).await?;
        if self.probes.load(Ordering::Relaxed) >= 2 {
            match self.fault {
                "conflict" => state.position_qty += Decimal::ONE,
                "open" => state.open_orders_count = 1,
                "stale" => state.observed_at_ms = now - 1,
                "future" => state.observed_at_ms = now + 1,
                "not_authoritative" => state.is_authoritative = false,
                "account_429" => bail!("HTTP 429"),
                _ => {}
            }
        }
        Ok(state)
    }
    async fn shutdown_order_pool(&self) -> Result<Option<ShutdownOrderPool>> {
        let n = self.probes.fetch_add(1, Ordering::Relaxed);
        assert!(n < 2);
        let mut pool = ShutdownOrderPool {
            used: if n == 0 { 10 } else { 9 },
            cap: 10,
            next_available_ms: Some(if n == 0 { 70 } else { 0 }),
        };
        match (self.fault, n) {
            ("live_no_pool", _) => return Ok(None),
            ("read_header", 0) | ("refresh_header", 1) => {
                guards::receive_429()?;
                pool.used = 9;
                pool.next_available_ms = Some(0);
            }
            ("ready" | "late_limit" | "limit_body_stalled", _) => {
                pool.used = 9;
                pool.next_available_ms = Some(0);
            }
            ("headroom_wait", _) | ("headroom_missing", _) => {
                pool.used = 9;
                pool.next_available_ms = (self.fault == "headroom_wait").then_some(50);
            }
            ("zero_delay", _) => pool.next_available_ms = Some(0),
            ("boundary", _) => pool.next_available_ms = Some(750),
            ("missing_delay", 1) => pool.next_available_ms = None,
            ("over", _) => pool.used = 11,
            ("unknown", _) => pool.next_available_ms = None,
            ("past", _) => pool.next_available_ms = Some(T - 1),
            ("late", _) => pool.next_available_ms = Some(u64::MAX),
            ("zero", _) => {
                pool.used = 0;
                pool.cap = 0;
            }
            ("timeout", _) => return std::future::pending().await,
            ("read_429", 0) | ("refresh_429", 1) => bail!("HTTP 429"),
            ("still_empty", 1) => pool.used = 10,
            ("moved", 1) => pool.next_available_ms = Some(300),
            ("missing", 1) => return Ok(None),
            _ => {}
        }
        Ok(Some(pool))
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let fill = self.sim.submit_order(req).await?;
        match self.fault {
            "late_limit" => {
                tokio::time::sleep(Duration::from_millis(10_100)).await;
                guards::limited_ack("limit_header", fill)
            }
            "limit_body_stalled" => {
                guards::limited_ack("limit_header", fill)?;
                std::future::pending().await
            }
            _ => Ok(fill),
        }
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn query_order_terminal(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        panic!("unexpected recovery")
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_late_limit_and_stalled_body_keep_the_38_slot_fence() -> Result<()> {
    for fault in ["late_limit", "limit_body_stalled"] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "TEST-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let primary = Metered {
            sim: p.clone(),
            probes: AtomicUsize::new(0),
            fault,
        };
        let (dir, journal) = temp_journal("late_limit", T);
        let mut slot =
            PairBasisCoordinator::new(cfg, primary, h.clone(), 400., 20_000, Some(journal))?;
        let start = ShutdownBudget::mono_now();
        let mut budget = ShutdownBudget::for_portfolio(start, 38);
        budget.set_recent_load((0, 0));
        assert!(slot.flatten_for_shutdown_in(T, &mut budget).await.is_err());
        let elapsed = ShutdownBudget::mono_now().duration_since(start);
        if fault == "late_limit" {
            // Dropping the submission at 10s would discard this header.
            assert!(elapsed >= Duration::from_millis(10_100));
            assert!(elapsed < Duration::from_secs(30));
        } else {
            // 65s minus the first-leg proof, hedge and second-leg reserves.
            assert!(elapsed >= Duration::from_millis(62_750));
            assert!(elapsed < Duration::from_secs(65));
        }
        assert_eq!(slot.primary.probes.load(Ordering::Relaxed), 1);
        assert_eq!(p.submitted_orders().len(), 1);
        assert!(p.position().is_zero() && h.submitted_orders().is_empty());
        assert_eq!(slot.journal.as_ref().unwrap().unresolved_count(), 1);
        assert!(budget.write_fenced(VenueKind::Arcus));
        assert!(!budget.write_fenced(VenueKind::TradeXyz));
        drop(slot);
        assert!(ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl")).is_err());
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_pool_only_resumes_before_writes_and_after_exact_fresh_inventory() -> Result<()> {
    for arcus_primary in [true, false] {
        for (fault, probes, ok) in [
            ("ready", 1, true),
            ("recovered", 2, true),
            ("zero_delay", 1, false),
            ("boundary", 1, false),
            ("headroom_wait", 1, false),
            ("headroom_missing", 1, false),
            ("missing_delay", 2, false),
            ("preblocked", 0, false),
            ("pressure", 0, false),
            ("deadline", 0, false),
            ("over", 1, false),
            ("zero", 1, false),
            ("past", 1, false),
            ("late", 1, false),
            ("unknown", 1, false),
            ("read_429", 1, false),
            ("read_header", 1, false),
            ("refresh_header", 2, false),
            ("timeout", 1, false),
            ("still_empty", 2, false),
            ("moved", 2, false),
            ("missing", 2, false),
            ("refresh_429", 2, false),
            ("account_429", 2, false),
            ("open", 2, false),
            ("conflict", 2, false),
            ("stale", 2, false),
            ("future", 2, false),
            ("not_authoritative", 2, false),
        ] {
            let arcus = spec(VenueKind::Arcus, "NVDA-USD");
            let hl = spec(VenueKind::TradeXyz, "xyz:NVDA");
            let (ps, hs) = if arcus_primary {
                (arcus, hl)
            } else {
                (hl, arcus)
            };
            let mut cfg = mk_test_cfg("pool_check", ps.clone(), hs.clone(), false);
            cfg.max_order_usd = 50.;
            let p = SimVenuePort::new(ps, 200.)?;
            let h = SimVenuePort::new(hs, 200.)?;
            for sim in [&p, &h] {
                sim.set_book(book(T, "100", "100.1"));
            }
            let qty = Decimal::new(3, 1);
            p.set_position(qty);
            h.set_position(-qty);
            let wrap = |sim: SimVenuePort| Metered {
                sim,
                probes: AtomicUsize::new(0),
                fault,
            };
            let mut coord = PairBasisCoordinator::new(
                cfg,
                wrap(p.clone()),
                wrap(h.clone()),
                400.,
                20_000,
                None,
            )?;
            let start = ShutdownBudget::mono_now();
            let mut budget = ShutdownBudget::new(start);
            budget.set_recent_load((0, if fault == "pressure" { 861 } else { 0 }));
            if fault == "preblocked" {
                budget.rate_limited(VenueKind::Arcus);
            }
            if fault == "deadline" {
                budget.write_until = start + Duration::from_millis(2999);
            }
            let result = coord.flatten_for_shutdown_in(T, &mut budget).await;
            assert_eq!(
                result.is_ok(),
                ok,
                "fault {fault} primary={arcus_primary}: {result:?}"
            );
            for port in [&coord.primary, &coord.hedge] {
                let arcus = port.spec().venue == VenueKind::Arcus;
                assert_eq!(
                    port.probes.load(Ordering::Relaxed),
                    if arcus { probes } else { 0 },
                    "{fault}"
                );
                assert_eq!(
                    port.sim.submitted_orders().len(),
                    usize::from(ok),
                    "{fault}"
                );
            }
            if fault == "recovered" {
                assert!(ShutdownBudget::mono_now() >= start + Duration::from_millis(70));
                assert_eq!((p.account_queries(), h.account_queries()), (3, 3));
            }
            if matches!(fault, "read_header" | "refresh_header") {
                assert!(budget.write_fenced(VenueKind::Arcus));
                assert!(!budget.write_fenced(VenueKind::TradeXyz));
            }
            if !ok {
                assert_eq!((p.position(), h.position()), (qty, -qty));
                assert_eq!((p.book_queries(), h.book_queries()), (0, 0));
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_live_arcus_pool_cannot_use_simulation_fallback() -> Result<()> {
    let (mut cfg, _, h) = matched_pair()?;
    cfg.primary = spec(VenueKind::Arcus, "TEST-USD");
    let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
    p.set_book(book(T, "100", "100.1"));
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let primary = Metered {
        sim: p.clone(),
        probes: AtomicUsize::new(0),
        fault: "live_no_pool",
    };
    let (dir, journal) = temp_journal("live_no_pool", T);
    let mut slot = PairBasisCoordinator::new(cfg, primary, h.clone(), 400., 20_000, Some(journal))?;
    let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
    budget.set_recent_load((0, 0));
    assert!(slot.flatten_for_shutdown_in(T, &mut budget).await.is_err());
    assert_eq!(slot.primary.probes.load(Ordering::Relaxed), 1);
    assert!(budget.write_fenced(VenueKind::Arcus));
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    drop(slot);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_pool_protects_only_confirmed_healthy_excess_before_wait() -> Result<()> {
    for (fault, arcus_size, hl_size, expected) in [
        ("unknown", 2, 4, 2),
        ("unknown", 4, 2, 2),
        ("conflict", 2, 4, 4),
        ("open", 2, 4, 4),
    ] {
        let a = spec(VenueKind::Arcus, "NVDA-USD");
        let b = spec(VenueKind::TradeXyz, "xyz:NVDA");
        let mut cfg = mk_test_cfg("pool_excess", a.clone(), b.clone(), false);
        cfg.max_order_usd = 50.;
        let p = SimVenuePort::new(a, 200.)?;
        let h = SimVenuePort::new(b, 200.)?;
        for sim in [&p, &h] {
            sim.set_book(book(T, "100", "100.1"));
        }
        p.set_position(Decimal::new(arcus_size, 1));
        h.set_position(Decimal::new(-hl_size, 1));
        let primary = Metered {
            sim: p.clone(),
            probes: AtomicUsize::new(0),
            fault,
        };
        let mut c = PairBasisCoordinator::new(cfg, primary, h.clone(), 400., 20_000, None)?;
        assert!(c.flatten_for_shutdown(T).await.is_err());
        assert!(p.submitted_orders().is_empty());
        assert_eq!(h.position(), Decimal::new(-expected, 1), "{fault}");
        assert_eq!(h.submitted_orders().len(), usize::from(expected != hl_size));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_pool_skips_wait_that_would_starve_remaining_proof_budget() -> Result<()> {
    let a = spec(VenueKind::Arcus, "NVDA-USD");
    let b = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let mut cfg = mk_test_cfg("pool_starve", a.clone(), b.clone(), false);
    cfg.max_order_usd = 50.;
    let p = SimVenuePort::new(a, 200.)?;
    let h = SimVenuePort::new(b, 200.)?;
    for sim in [&p, &h] {
        sim.set_book(book(T, "100", "100.1"));
    }
    p.set_position(Decimal::new(3, 1));
    h.set_position(-Decimal::new(3, 1));

    struct WaitPool {
        sim: SimVenuePort,
        probes: AtomicUsize,
        wait_ms: u64,
    }
    #[async_trait]
    impl VenuePort for WaitPool {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(now).await
        }
        async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now).await
        }
        async fn shutdown_order_pool(&self) -> Result<Option<ShutdownOrderPool>> {
            self.probes.fetch_add(1, Ordering::Relaxed);
            Ok(Some(ShutdownOrderPool {
                used: 10,
                cap: 10,
                next_available_ms: Some(self.wait_ms),
            }))
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    let primary = WaitPool {
        sim: p.clone(),
        probes: AtomicUsize::new(0),
        wait_ms: 500,
    };
    let mut coord = PairBasisCoordinator::new(cfg, primary, h.clone(), 400., 20_000, None)?;
    let start = ShutdownBudget::mono_now();
    let mut budget = ShutdownBudget::new(start);
    // Burn 1,200 ms of shared 3,000 ms proof budget -> 1,800 ms remaining (< 1,500 ms + 500 ms wait).
    let mut dummy_allowance = Duration::from_millis(1_500);
    budget
        .probe(&mut dummy_allowance, Default::default(), async {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            Ok(())
        })
        .await?;
    let before = ShutdownBudget::mono_now();
    let res = coord.flatten_for_shutdown_in(T, &mut budget).await;
    assert!(
        res.is_err(),
        "cannot reduce Arcus pair when pool wait exceeds remaining budget"
    );
    assert_eq!(
        coord.primary.probes.load(Ordering::Relaxed),
        1,
        "must skip wait and second probe"
    );
    assert_eq!(
        ShutdownBudget::mono_now(),
        before,
        "must not sleep 500ms and starve sibling slots"
    );
    // Remaining proof budget (>= 1,500 ms) must stay intact for non-Arcus HL-only sibling slots!
    assert!(
        budget
            .admit_pair(VenueKind::TradeXyz, VenueKind::Entropy)
            .is_ok(),
        "sibling HL-only slots must stay admissible"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_post_429_preserves_locked_inventory_across_22_remaining_pairs() -> Result<()> {
    let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
    budget.set_recent_load((0, 0));
    let arcus = spec(VenueKind::Arcus, "NVDA-USD");
    let hl = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let p = SimVenuePort::new(arcus.clone(), 200.)?;
    let h = SimVenuePort::new(hl.clone(), 200.)?;
    for sim in [&p, &h] {
        sim.set_book(book(T, "100", "100.1"));
    }
    p.set_position(Decimal::new(15, 2));
    h.set_position(-p.position());
    let cfg = mk_test_cfg("pool_cut", arcus.clone(), hl.clone(), false);
    let mut first = PairBasisCoordinator::new(
        cfg,
        lose(&p, &h, "submit_429"),
        h.clone(),
        400.,
        20_000,
        None,
    )?;
    assert!(first.flatten_for_shutdown_in(T, &mut budget).await.is_err());
    assert_eq!(p.submitted_orders().len(), 1);
    assert!(h.submitted_orders().is_empty());
    assert!(budget.is_rate_limited(VenueKind::Arcus));

    let z = Decimal::ZERO;
    let tiny = Decimal::new(1, 28);
    let lot = Decimal::new(1, 2);
    let q = Decimal::new(2, 1);
    // Each row represents the original portfolio's post-cancel observations.
    // No second read may be sent into the fenced domain to confirm surprises.
    let mut checked = 0;
    for sign in [-Decimal::ONE, Decimal::ONE] {
        for (locked, healthy, step, confirmed, removable) in [
            (q, q, lot, true, z),
            (q + q, q, lot, true, z),
            (q, q + q, lot, true, q),
            (q, q + q, lot, false, z),
            (q, q + lot / Decimal::TWO, lot, true, z),
            (q, q + q + lot / Decimal::TWO, lot, true, q),
            (q, q + q, Decimal::ONE, true, z),
            (q, q + q, Decimal::ONE, false, z),
            (tiny, 4.into(), 2.into(), true, 2.into()),
            (tiny, 4.into(), 2.into(), false, z),
            (tiny, 10.into(), 2.into(), true, z),
        ] {
            let mut venue = hl.clone();
            venue.step_size = step;
            venue.min_order_size = step;
            let mut cfg = mk_test_cfg("pool_tail", arcus.clone(), venue.clone(), false);
            cfg.max_order_usd = 2000.;
            let p = SimVenuePort::new(arcus.clone(), 2000.)?;
            let h = SimVenuePort::new(venue, 2000.)?;
            h.set_book(book(T, "100", "100.1"));
            p.set_position(sign * locked);
            h.set_position(-sign * healthy);
            let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 4000., 20_000, None)?;
            if confirmed {
                c.core
                    .reconcile_positions(p.position(), h.position(), T, T, T);
            }
            let cancels = (Ok(0), Ok(0));
            let accounts = (p.fetch_account(T).await, h.fetch_account(T).await);
            let (sent, result) = c
                .flatten_prepared_in(T, &cancels, &accounts, &mut budget)
                .await;
            assert!(result.is_err());
            assert!(budget.is_rate_limited(VenueKind::Arcus));
            assert!(p.submitted_orders().is_empty());
            assert_eq!(
                (p.account_queries(), p.book_queries(), p.cancel_calls()),
                (1, 0, 0)
            );
            assert_eq!(p.position(), sign * locked);
            let orders = h.submitted_orders();
            assert_eq!(sent, !removable.is_zero(), "case {checked}");
            assert_eq!(h.book_queries(), usize::from(sent), "case {checked}");
            assert_eq!(orders.len(), usize::from(sent));
            if let [order] = orders.as_slice() {
                assert!(order.reduce_only);
                assert_eq!(order.is_buy, sign.is_sign_positive());
                assert_eq!(order.qty, removable, "case {checked}");
            }
            assert_eq!(h.position(), -sign * (healthy - removable));
            assert!(h.position().abs() >= locked.min(healthy));
            checked += 1;
        }
    }
    assert_eq!(checked, 22);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_429_spares_healthy_quotes_for_actionable_excess_in_last_slot() -> Result<()> {
    for fault in ["prepare_header", "submit_429"] {
        let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
        budget.set_recent_load((0, 0));
        let arcus = spec(VenueKind::Arcus, "NVDA-USD");
        let mut hl = spec(VenueKind::TradeXyz, "xyz:NVDA");
        hl.step_size = Decimal::new(1, 2);
        hl.min_order_size = Decimal::new(2, 2);
        let cfg = mk_test_cfg("tail_budget", arcus.clone(), hl.clone(), false);
        // Keep both protective prices below the fixture's $20 order cap.
        let qty = Decimal::new(15, 2);
        let p = SimVenuePort::new(arcus.clone(), 200.)?;
        let h = SimVenuePort::new(hl.clone(), 200.)?;
        for sim in [&p, &h] {
            sim.set_book(book(T, "100", "100.1"));
        }
        p.set_position(qty);
        h.set_position(-qty);
        let (dir, j) = temp_journal("tail_budget", T);
        let mut first = PairBasisCoordinator::new(
            cfg.clone(),
            lose(&p, &h, fault),
            h.clone(),
            400.,
            20_000,
            Some(j),
        )?;
        let failure = first
            .flatten_for_shutdown_in(T, &mut budget)
            .await
            .unwrap_err();
        let sent = usize::from(fault == "submit_429");
        assert_eq!(p.submitted_orders().len(), sent);
        assert_eq!(first.journal.as_ref().unwrap().unresolved_count(), sent);
        assert!(h.submitted_orders().is_empty());
        assert!(
            budget.is_rate_limited(VenueKind::Arcus),
            "{fault}: {failure}"
        );
        drop(first);
        std::fs::remove_dir_all(dir)?;

        for i in 0..22 {
            // Alternately below a step or below the partial minimum. The
            // last slot alone has a confirmed, lot-aligned excess.
            let last = i == 21;
            let extra = if last {
                qty
            } else {
                Decimal::new(if i % 2 == 0 { 5 } else { 19 }, 3)
            };
            let p = SimVenuePort::new(arcus.clone(), 200.)?;
            let h = SimVenuePort::new(hl.clone(), 200.)?;
            p.set_position(qty);
            h.set_position(-qty - extra);
            h.set_book(book(T, "100", "100.1"));
            let mut slot =
                PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 400., 20_000, None)?;
            slot.core
                .reconcile_positions(p.position(), h.position(), T, T, T);
            let accounts = (p.fetch_account(T).await, h.fetch_account(T).await);
            let (dispatched, result) = slot
                .flatten_prepared_in(T, &(Ok(0), Ok(0)), &accounts, &mut budget)
                .await;
            assert!(result.is_err() && budget.is_rate_limited(VenueKind::Arcus));
            assert_eq!(p.position(), qty);
            assert_eq!(
                (p.account_queries(), p.book_queries(), p.cancel_calls()),
                (1, 0, 0)
            );
            assert!(p.submitted_orders().is_empty());
            assert_eq!(h.book_queries(), usize::from(last));
            assert_eq!(dispatched, last);
            assert_eq!(h.submitted_orders().len(), usize::from(last));
            assert_eq!(h.position(), if last { -qty } else { -qty - extra });
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_arcus_lock_preserves_hl_sweep_reserve_through_journal() -> Result<()> {
    let q = Decimal::new(2, 1);
    check_locked_hl_capacity(VenueKind::Arcus, q, -q - q, -q).await
}

#[tokio::test(start_paused = true)]
async fn shutdown_arcus_lock_reserves_hl_sweep_for_naked_and_same_side_legs() -> Result<()> {
    for q in [Decimal::new(2, 1), Decimal::new(-2, 1)] {
        for primary in [Decimal::ZERO, q] {
            check_locked_hl_capacity(VenueKind::Arcus, primary, q + q, Decimal::ZERO).await?;
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_arcus_lock_protects_sweep_in_later_hl_only_slots() -> Result<()> {
    for untouched in [VenueKind::Entropy, VenueKind::TradeXyz] {
        for q in [Decimal::new(2, 1), Decimal::new(-2, 1)] {
            check_locked_hl_capacity(untouched, q, -q - q, -q).await?;
            check_locked_hl_capacity(untouched, Decimal::ZERO, q + q, Decimal::ZERO).await?;
        }
    }
    Ok(())
}

async fn check_locked_hl_capacity(
    untouched: VenueKind,
    protected: Decimal,
    initial_qty: Decimal,
    residual: Decimal,
) -> Result<()> {
    // The HL-family ceiling of 1200 must leave 128 for the final sweep.
    // A REST quote costs two and a single-order action one.
    for (before_book, after_book, after_journal, books, sent, cancelled) in [
        (1069, 1071, 1071, 1, true, false),
        (1070, 1070, 1070, 0, false, false),
        (1072, 1072, 1072, 0, false, false),
        (u32::MAX, u32::MAX, u32::MAX, 0, false, false),
        (1069, 1072, 1072, 1, false, false),
        (1069, 1071, 1072, 1, false, true),
    ] {
        let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
        budget.rate_limited(VenueKind::Arcus);
        let (mut cfg, mut p, h) = matched_pair()?;
        if untouched == VenueKind::Arcus {
            cfg.primary = spec(untouched, "NVDA-USD");
            p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        }
        let (other, target) = if untouched == cfg.primary.venue {
            (&p, &h)
        } else {
            (&h, &p)
        };
        assert_eq!(other.spec().venue, untouched);
        other.set_position(protected);
        target.set_position(initial_qty);
        let (dir, journal) = temp_journal("excess_capacity", T);
        let path = dir.join("journal.jsonl");
        let mut slot =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, Some(journal))?;
        slot.core
            .reconcile_positions(p.position(), h.position(), T, T, T);
        let accounts = (p.fetch_account(T).await, h.fetch_account(T).await);
        let initial = path.metadata()?.len();
        let file = path.clone();
        let meter = target.clone();
        budget.recent_override = Some(Box::new(move || {
            let hl = if file.metadata().unwrap().len() > initial {
                after_journal
            } else if meter.book_queries() > 0 {
                after_book
            } else {
                before_book
            };
            (hl, u32::MAX, 0)
        }));
        let (dispatched, result) = slot
            .flatten_prepared_in(T, &(Ok(0), Ok(0)), &accounts, &mut budget)
            .await;
        let log = std::fs::read_to_string(&path)?;
        let pending = slot.journal.as_ref().unwrap().unresolved_count();
        drop(slot);
        std::fs::remove_dir_all(dir)?;
        assert_eq!(result.is_ok(), protected.is_zero() && sent);
        assert!(budget.is_rate_limited(VenueKind::Arcus));
        assert!(!budget.is_rate_limited(VenueKind::TradeXyz));
        assert_eq!(other.position(), protected);
        assert_eq!(other.account_queries(), 1);
        assert_eq!(other.book_queries(), 0);
        assert_eq!(other.cancel_calls(), 0);
        assert!(other.submitted_orders().is_empty());
        assert_eq!(target.book_queries(), books);
        assert_eq!(dispatched, sent);
        assert_eq!(target.submitted_orders().len(), usize::from(sent));
        assert_eq!(target.position(), if sent { residual } else { initial_qty });
        assert_eq!(pending, 0);
        assert_eq!(
            log.contains("shutdown_excess_headroom_lost_before_send"),
            cancelled
        );
        assert_eq!(log.contains("intent_pending_create"), sent || cancelled);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_locked_primary_permits_one_capped_confirmed_excess_only() -> Result<()> {
    let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
    budget.set_recent_load((0, 0));
    budget.rate_limited(VenueKind::Arcus);
    let locked = Decimal::new(2, 1);
    for (buy, cross, fault, want_lots) in [
        (true, false, "ok", 30),
        (false, false, "ok", 30),
        (true, true, "ok", 29),
        (false, true, "ok", 30),
        (true, false, "unconfirmed", 0),
        (true, false, "minimum", 0),
        (true, false, "stale", 0),
        (true, false, "open", 0),
        (true, false, "same_sign", 0),
        (true, false, "wire_cap", 0),
        // Both preparation stages can violate the protective limit while
        // still fitting the USD cap on 0.30 units.
        (true, false, "tick_worse", 0),
        (false, false, "tick_worse", 0),
        (true, false, "wire_worse", 0),
        (false, false, "wire_worse", 0),
        (true, false, "partial", 30),
    ] {
        let primary = spec(VenueKind::Arcus, "NVDA-USD");
        let mut hedge = spec(VenueKind::TradeXyz, "xyz:NVDA");
        if cross {
            hedge.settlement_currency = Some("USDG".into());
        }
        if fault == "minimum" {
            hedge.min_order_size = Decimal::new(31, 2);
        }
        let mut cfg = mk_test_cfg("locked_clip", primary.clone(), hedge.clone(), false);
        cfg.max_order_usd = 30.12;
        let p = SimVenuePort::new(primary, 200.)?;
        let h = SimVenuePort::new(hedge, 200.)?;
        let sign = if buy { Decimal::ONE } else { -Decimal::ONE };
        let h_before = -sign * Decimal::new(9, 1);
        let p_before = if fault == "same_sign" {
            -locked
        } else {
            sign * locked
        };
        p.set_position(p_before);
        h.set_position(h_before);
        h.set_book(book(
            if fault == "stale" { T - 60_000 } else { T },
            "99.9",
            "100",
        ));
        if fault == "partial" {
            h.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
        }
        let mode = if matches!(fault, "wire_cap" | "wire_worse" | "tick_worse") {
            fault
        } else {
            "normal"
        };
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), lose(&h, &p, mode), 400., 20_000, None)?;
        if fault != "unconfirmed" {
            c.core.reconcile_positions(p_before, h_before, T, T, T);
        }
        let mut hs = h.fetch_account(T).await?;
        if fault == "open" {
            hs.open_orders_count = 1;
        }
        let (sent, res) = c
            .flatten_prepared_in(
                T,
                &(Ok(0), Ok(0)),
                &(p.fetch_account(T).await, Ok(hs)),
                &mut budget,
            )
            .await;
        assert!(res.is_err() && c.is_halted(), "{fault}");
        assert_eq!(sent, want_lots > 0, "{fault}");
        assert!(budget.is_rate_limited(VenueKind::Arcus));
        assert_eq!(p.position(), p_before);
        assert!(p.submitted_orders().is_empty());
        assert_eq!(
            (p.account_queries(), p.book_queries(), p.cancel_calls()),
            (1, 0, 0)
        );
        let orders = h.submitted_orders();
        assert_eq!(orders.len(), usize::from(want_lots > 0), "{fault}");
        if let [order] = orders.as_slice() {
            assert!(order.reduce_only && order.is_buy == buy && order.tif == OrderTimeInForce::Ioc);
            assert_eq!(order.qty, Decimal::new(want_lots, 2));
            let band = if cross {
                Decimal::new(1003, 3)
            } else {
                Decimal::ONE
            };
            assert!(order.limit_price * order.qty * band <= Decimal::new(3012, 2));
            assert_eq!(h.book_queries(), 1);
            assert!(h.position().abs() < h_before.abs());
            assert!(h.position().abs() >= locked);
            assert!(h.position().is_sign_positive() == h_before.is_sign_positive());
        } else {
            assert_eq!(h.position(), h_before);
        }
    }
    Ok(())
}
