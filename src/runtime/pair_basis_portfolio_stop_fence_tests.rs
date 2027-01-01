use super::*;

#[derive(Clone)]
struct SweepTestLeg {
    sim: SimVenuePort,
    fault: &'static str,
    lists: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
}

impl SweepTestLeg {
    fn new(sim: SimVenuePort, fault: &'static str) -> Self {
        Self {
            sim,
            fault,
            lists: Arc::default(),
            polls: Arc::default(),
        }
    }
}

#[async_trait]
impl VenuePort for SweepTestLeg {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        match self.fault {
            "book_429" => bail!("synthetic HTTP 429"),
            "book_stall" => return std::future::pending().await,
            _ => (),
        }
        self.sim.fetch_book(ms).await
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        if self.fault == "initial_account_429"
            || (self.fault == "post_cancel_429" && self.polls.load(Ordering::SeqCst) != 0)
        {
            bail!("synthetic HTTP 429");
        }
        self.sim.fetch_account(ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        let attempt = self.polls.fetch_add(1, Ordering::SeqCst);
        match (self.fault, attempt) {
            ("cancel_stall", 0) => return std::future::pending().await,
            ("wait_to_send", _) => tokio::task::yield_now().await,
            ("initial_429", 0) | ("final_429", 1) => bail!("synthetic HTTP 429"),
            _ => (),
        }
        self.sim.cancel_all().await
    }
    async fn shutdown_open_orders_absent_since(&self, _: u64, _: Instant) -> Result<usize> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        match self.fault {
            "listing_429" => bail!("synthetic HTTP 429"),
            "listing_nonzero" => Ok(1), // A faulty adapter must still fail closed.
            _ => Ok(0),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_sweep_keeps_book_429_when_sibling_stalls_to_write_deadline() {
    for primary_limited in [true, false] {
        let (base, p, h) = build_38_slot_portfolio(Arc::default()).remove(15);
        p.sim.set_position(d("0.20"));
        h.sim.set_position(d("-0.20"));
        let fault = |limited| if limited { "book_429" } else { "book_stall" };
        let p = SweepTestLeg::new(p.sim, fault(primary_limited));
        let h = SweepTestLeg::new(h.sim, fault(!primary_limited));
        let mut slots = [PairBasisCoordinator::new(
            base.config().clone(),
            p.clone(),
            h.clone(),
            1000.,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap()];
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut slots, None, || T0).await;
        assert_eq!(errs.len(), 1);
        assert!(!reports[0].clean_shutdown_verified);
        for leg in [&p, &h] {
            assert!(leg.sim.submitted_orders().is_empty());
            // Without a dispatched order the limited lane must stay completely
            // idle during the final sweep. The other lane verifies as usual.
            let expected = if leg.fault == "book_429" { 1 } else { 2 };
            assert_eq!(leg.polls.load(Ordering::SeqCst), expected);
            assert_eq!(leg.sim.account_queries(), expected);
            assert_eq!(leg.lists.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn shutdown_sweep_drops_unsent_sibling_cancel_after_shared_hl_limit() {
    let (base, p, h) = build_38_slot_portfolio(Arc::default()).remove(0);
    let p = SweepTestLeg::new(p.sim, "initial_429");
    let h = SweepTestLeg::new(h.sim, "wait_to_send");
    let mut slots = [PairBasisCoordinator::new(
        base.config().clone(),
        p.clone(),
        h.clone(),
        1000.,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap()];
    let (reports, errs) = reconcile::shutdown_and_verify_portfolio(&mut slots, None, || T0).await;
    assert_eq!(errs.len(), 1);
    assert!(!reports[0].clean_shutdown_verified);
    assert_eq!(p.polls.load(Ordering::SeqCst), 1);
    assert_eq!(h.polls.load(Ordering::SeqCst), 1);
    assert_eq!((p.sim.cancel_calls(), h.sim.cancel_calls()), (0, 0));
    assert_eq!((p.sim.account_queries(), h.sim.account_queries()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn shutdown_fenced_stale_inventory_single() {
    stale_inventory_cases("single").await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_fenced_stale_inventory_portfolio() {
    stale_inventory_cases("portfolio").await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_fenced_stale_inventory_prepared() {
    stale_inventory_cases("prepared").await;
}

async fn stale_inventory_cases(route: &str) {
    use crate::strategy::pair_basis::ShutdownBudget;
    for primary in [true, false] {
        for sign in [Decimal::ONE, -Decimal::ONE] {
            for fault in ["inherited", "initial_429", "post_cancel_429"] {
                let (base, p, h) = build_38_slot_portfolio(Arc::default()).remove(15);
                let p = SweepTestLeg::new(p.sim, if primary { fault } else { "" });
                let h = SweepTestLeg::new(h.sim, if primary { "" } else { fault });
                let mut slot = PairBasisCoordinator::new(
                    base.config().clone(),
                    p.clone(),
                    h.clone(),
                    1000.,
                    utc_day_from_ms(T0),
                    None,
                )
                .unwrap();
                let (blocked, healthy) = if primary { (&p, &h) } else { (&h, &p) };
                let q = d("0.40") * sign;
                // Only the unavailable venue changed. Local records now suggest
                // an excess on the healthy leg, although the hedge is intact.
                blocked.sim.set_position(q / Decimal::TWO);
                healthy.sim.set_position(-q);
                slot.reconcile_from_venues(T0).await.unwrap();
                let previous_queries = blocked.sim.account_queries();
                blocked.sim.set_position(q);
                let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
                budget.set_recent_load((0, 0));
                let mut telemetry = telemetry::PortfolioTelemetry::from_env("shutdown_test", T0);
                if fault == "inherited" {
                    budget.rate_limited(blocked.spec().venue);
                    telemetry.record_pair_error(
                        blocked.spec().venue.as_str(),
                        healthy.spec().venue.as_str(),
                        "primary HTTP 429",
                        T0,
                    );
                    assert!(telemetry.venue_in_cooldown(blocked.spec().venue.as_str(), T0 + 1));
                    assert!(!telemetry.venue_in_cooldown(healthy.spec().venue.as_str(), T0 + 1));
                }
                let context = format!("{route}/{primary}/{sign}/{fault}");
                match route {
                    "single" => {
                        assert!(
                            slot.flatten_for_shutdown_in(T0 + 1, &mut budget)
                                .await
                                .is_err()
                        );
                    }
                    "portfolio" => {
                        let (reports, errors) = reconcile::shutdown_and_verify_portfolio_since(
                            std::slice::from_mut(&mut slot),
                            None,
                            || T0 + 1,
                            Instant::now(),
                            Some(&telemetry),
                        )
                        .await;
                        assert_eq!(errors.len(), 1, "{context}");
                        assert!(!reports[0].clean_shutdown_verified, "{context}");
                    }
                    _ => {
                        let omit = || anyhow::anyhow!("omitted after domain cooldown");
                        let limited = || anyhow::anyhow!("synthetic HTTP 429");
                        let cancel = if fault == "initial_429" {
                            Err(limited())
                        } else {
                            Ok(0)
                        };
                        let missing = if fault == "post_cancel_429" {
                            Err(limited())
                        } else {
                            Err(omit())
                        };
                        let snapshot = healthy.fetch_account(T0 + 1).await;
                        let (cancels, accounts) = if primary {
                            ((cancel, Ok(0)), (missing, snapshot))
                        } else {
                            ((Ok(0), cancel), (snapshot, missing))
                        };
                        let (_, result) = slot
                            .flatten_prepared_in(T0 + 1, &cancels, &accounts, &mut budget)
                            .await;
                        assert!(result.is_err());
                    }
                }
                assert_eq!(healthy.sim.submitted_orders().len(), 0, "{context}");
                assert!(blocked.sim.submitted_orders().is_empty(), "{context}");
                assert_eq!(healthy.sim.book_queries(), 0, "{context}");
                assert_eq!(
                    (blocked.sim.position(), healthy.sim.position()),
                    (q, -q),
                    "{context}"
                );
                assert!(!slot.shutdown_dispatched(), "{context}");
                if route != "portfolio" {
                    assert!(budget.is_rate_limited(blocked.spec().venue), "{context}");
                    assert!(!budget.is_rate_limited(healthy.spec().venue), "{context}");
                }
                if fault == "inherited" {
                    assert_eq!(
                        (
                            blocked.polls.load(Ordering::SeqCst),
                            blocked.sim.account_queries()
                        ),
                        (0, previous_queries),
                        "{context}"
                    );
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_single_preparation_preserves_domain_fence_even_on_sibling_timeout() {
    use crate::strategy::pair_basis::ShutdownBudget;
    for idx in [0, 15] {
        for (fault, sibling) in [
            ("inherited", ""),
            ("initial_account_429", ""),
            ("initial_429", ""),
            ("initial_429", "cancel_stall"),
            ("post_cancel_429", ""),
        ] {
            let (base, p, h) = build_38_slot_portfolio(Arc::default()).remove(idx);
            p.sim.set_position(d("0.20"));
            h.sim.set_position(d("-0.20"));
            let p = SweepTestLeg::new(p.sim, fault);
            let h = SweepTestLeg::new(h.sim, sibling);
            let mut slot = PairBasisCoordinator::new(
                base.config().clone(),
                p.clone(),
                h.clone(),
                1000.,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
            budget.set_recent_load((0, 0));
            if fault == "inherited" {
                budget.rate_limited(p.spec().venue);
            }
            assert!(slot.flatten_for_shutdown_in(T0, &mut budget).await.is_err());
            assert!(budget.is_rate_limited(p.spec().venue), "{idx}/{fault}");
            assert_eq!(budget.is_rate_limited(h.spec().venue), idx == 0);
            assert!(!slot.shutdown_dispatched());
            let result =
                reconcile::verify_single_after_shutdown(&mut slot, || T0 + 100, &mut budget).await;
            assert!(result.is_err());
            assert_eq!(
                p.polls.load(Ordering::SeqCst),
                usize::from(matches!(fault, "initial_429" | "post_cancel_429"))
            );
            assert_eq!(
                h.polls.load(Ordering::SeqCst),
                if idx == 0 {
                    usize::from(fault == "post_cancel_429")
                } else {
                    2
                }
            );
            for leg in [&p, &h] {
                assert!(leg.sim.submitted_orders().is_empty());
                assert_eq!(leg.lists.load(Ordering::SeqCst), 0);
            }
        }
    }
}

#[tokio::test]
async fn shutdown_single_carries_post_429_into_read_only_verification() {
    use crate::strategy::pair_basis::ShutdownBudget;
    for idx in [0, 15] {
        for fault in ["post_429", "no_reserve", "listing_429", "listing_nonzero"] {
            let (base, p, h) = build_38_slot_portfolio(Arc::default()).remove(idx);
            p.sim.set_position(d("0.20"));
            h.sim.set_position(d("-0.20"));
            p.sim
                .push_outcome(SimOrderOutcome::SubmitError("HTTP 429".into()));
            let p = SweepTestLeg::new(p.sim, fault);
            let h = SweepTestLeg::new(h.sim, "");
            let mut slot = PairBasisCoordinator::new(
                base.config().clone(),
                p.clone(),
                h.clone(),
                1000.,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
            budget.set_recent_load((0, 0));
            assert!(slot.flatten_for_shutdown_in(T0, &mut budget).await.is_err());
            assert_eq!(p.sim.submitted_orders().len(), 1);
            assert!(h.sim.submitted_orders().is_empty());
            assert!(budget.is_rate_limited(p.spec().venue));
            assert_eq!((p.sim.cancel_calls(), h.sim.cancel_calls()), (1, 1));
            if fault == "no_reserve" {
                budget.set_recent_load((1200, 1500));
            }
            let previous = p.sim.account_queries();
            // Even independently flat balances cannot establish this order's terminal.
            p.sim.set_position(Decimal::ZERO);
            h.sim.set_position(Decimal::ZERO);
            let result =
                reconcile::verify_single_after_shutdown(&mut slot, || T0 + 100, &mut budget).await;
            assert!(result.is_err());
            assert_eq!(p.sim.cancel_calls(), 1, "{idx}/{fault}");
            assert_eq!(
                h.sim.cancel_calls(),
                1 + usize::from(idx == 15),
                "{idx}/{fault}"
            );
            assert_eq!(
                p.lists.load(Ordering::SeqCst),
                usize::from(fault != "no_reserve")
            );
            assert_eq!(
                p.sim.account_queries() - previous,
                usize::from(!matches!(fault, "no_reserve" | "listing_429"))
            );
        }
    }
}

#[tokio::test]
async fn shutdown_sweep_fences_initial_final_and_post_429_without_prior_flat_fallback() {
    for fault in [
        "initial_429",
        "final_429",
        "post_429",
        "listing_429",
        "listing_nonzero",
    ] {
        let mut slots = Vec::new();
        let mut primary = Vec::new();
        let post_limit = !matches!(fault, "initial_429" | "final_429");
        for (idx, (base, p, h)) in build_38_slot_portfolio(Arc::default())
            .into_iter()
            .skip(15)
            .take(3)
            .enumerate()
        {
            if idx < 2 {
                p.sim.set_position(d("0.20"));
                h.sim.set_position(d("-0.20"));
            }
            if post_limit && idx == 1 {
                p.sim
                    .push_outcome(SimOrderOutcome::SubmitError("synthetic HTTP 429".into()));
            }
            let p = SweepTestLeg::new(p.sim, if idx == 0 { fault } else { "" });
            primary.push(p.clone());
            slots.push(
                PairBasisCoordinator::new(
                    base.config().clone(),
                    p,
                    SweepTestLeg::new(h.sim, ""),
                    1000.,
                    utc_day_from_ms(T0),
                    None,
                )
                .unwrap(),
            );
        }
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut slots, None, || T0 + 100).await;
        assert_eq!(
            reports[0].clean_shutdown_verified,
            fault == "post_429",
            "{fault}"
        );
        assert_eq!(
            errs.len(),
            if fault == "post_429" { 2 } else { 3 },
            "{fault}"
        );
        // Slot 2 was already flat at the initial sweep. No fresh evidence
        // for its fenced primary means no post-write clean verdict.
        assert!(!reports[1].clean_shutdown_verified && !reports[2].clean_shutdown_verified);
        for (idx, p) in primary.iter().enumerate() {
            let (cancels, lists, accounts) = match fault {
                "initial_429" => (usize::from(idx == 0), 0, 0),
                "final_429" => (1 + usize::from(idx == 0), 0, 1),
                "listing_429" => (1, usize::from(idx == 0), 1),
                _ => (1, usize::from(idx < 2), 1 + usize::from(idx < 2)),
            };
            assert_eq!(p.polls.load(Ordering::SeqCst), cancels, "{fault}/{idx}");
            assert_eq!(p.lists.load(Ordering::SeqCst), lists, "{fault}/{idx}");
            assert_eq!(p.sim.account_queries(), accounts, "{fault}/{idx}");
            assert_eq!(
                p.sim.submitted_orders().len(),
                usize::from(fault != "initial_429" && idx < 2)
            );
        }
    }
}
