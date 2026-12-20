use super::*;

#[tokio::test]
async fn shutdown_38_slots_one_or_all_unknown_receipts_and_expired_window() {
    for failures in [0, 1, 38] {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let mut coords = Vec::new();
        let mut sims = Vec::new();
        for (i, (c, p, h)) in build_38_slot_portfolio(shared.clone())
            .into_iter()
            .enumerate()
        {
            p.sim.set_position(d("0.10"));
            h.sim.set_position(d("-0.10"));
            if i < failures {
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
            assert_eq!(h.submitted_orders().len(), usize::from(i >= failures));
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
