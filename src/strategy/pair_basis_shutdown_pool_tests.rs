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
            ("ready", _) => {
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
        self.sim.submit_order(req).await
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
            if !ok {
                assert_eq!((p.position(), h.position()), (qty, -qty));
                assert_eq!((p.book_queries(), h.book_queries()), (0, 0));
            }
        }
    }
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
