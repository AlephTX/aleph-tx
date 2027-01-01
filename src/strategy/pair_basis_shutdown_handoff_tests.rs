//! A venue may rate-limit the last ordinary order before the portfolio stops.
use super::*;
use crate::strategy::pair_basis::{ShutdownBudget, exec::entry::DispatchGate, ids::OrderPurpose};

#[tokio::test]
async fn ordinary_limit_stops_second_order_before_journaling_in_same_quota() -> Result<()> {
    use crate::strategy::pair_basis::{SweepFences, dispatch::submit_journaled_mode};
    let limits = SweepFences::default();
    let a = SimVenuePort::new(spec(VenueKind::Entropy, "io:NVDA"), 200.)?;
    let b = SimVenuePort::new(spec(VenueKind::TradeXyz, "xyz:NVDA"), 200.)?;
    let independent = SimVenuePort::new(spec(VenueKind::Arcus, "NVDA-USD"), 200.)?;
    let mut req = VenueOrderReq {
        client_order_id: "first".into(),
        is_buy: true,
        qty: Decimal::new(2, 1),
        limit_price: Decimal::from(101),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    for port in [&a, &b, &independent] {
        port.set_book(book(T, "99.9", "100"));
    }
    let first = lose(&a, &b, "submit_429");
    let receipt = submit_journaled_mode(&first, &req, T, false, |_| Ok(()), &limits).await?;
    assert_eq!(receipt.status, VenueOrderStatus::UncertainTimeout);
    assert_eq!(a.submitted_orders().len(), 1);
    req.client_order_id = "blocked".into();
    let blocked = submit_journaled_mode(
        &b,
        &req,
        T,
        true,
        |_| panic!("fenced order reached journal"),
        &limits,
    )
    .await;
    assert!(blocked.is_err());
    assert!(b.submitted_orders().is_empty());
    req.client_order_id = "independent".into();
    submit_journaled_mode(&independent, &req, T, false, |_| Ok(()), &limits).await?;
    assert_eq!(independent.submitted_orders().len(), 1);
    Ok(())
}

#[tokio::test]
async fn ordinary_order_429_prevents_sibling_shutdown_writes() -> Result<()> {
    let primary = spec(VenueKind::Arcus, "RKLB-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:RKLB");
    let mut cfg = mk_test_cfg("handoff", primary.clone(), hedge.clone(), false);
    cfg.first_leg_override = Some(LegRole::Primary);
    let p = SimVenuePort::new(primary, 100.)?;
    let h = SimVenuePort::new(hedge, 100.)?;
    p.set_book(book(T, "99.98", "100.00"));
    h.set_book(book(T, "100.20", "100.22"));
    let mut first = PairBasisCoordinator::new(
        cfg,
        lose(&p, &h, "submit_429"),
        h.clone(),
        200.,
        20_000,
        None,
    )?;
    let step = first
        .step(T, Some(FxQuote::new(1., 1., T)), SessionRegime::UsRth)
        .await?;
    assert!(matches!(step, PairStepOutcome::HaltedUncertain { .. }));
    assert_eq!(p.submitted_orders().len(), 1);
    assert!(h.submitted_orders().is_empty());
    let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
    budget.set_recent_load((0, 0));
    first.inherit_passive_limits(&mut budget);
    let (mut cfg, _, h) = matched_pair()?;
    cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
    let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
    p.set_book(book(T, "100", "100.1"));
    p.set_position(Decimal::new(2, 1));
    h.set_position(-p.position());
    let mut sibling = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
    let outcome = sibling.flatten_for_shutdown_in(T, &mut budget).await;
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    assert_eq!(
        (p.cancel_calls(), p.account_queries(), p.book_queries()),
        (0, 0, 0)
    );
    assert!(outcome.is_err() && budget.is_rate_limited(VenueKind::Arcus));
    assert!(!budget.is_rate_limited(VenueKind::TradeXyz));
    Ok(())
}

#[tokio::test]
async fn ordinary_order_limit_is_scoped_and_preserves_pending() -> Result<()> {
    for (leg, fault, error, limited) in [
        (LegRole::Primary, "prepare_header", None, true),
        (LegRole::Primary, "limit_header", None, true),
        (LegRole::Primary, "limit_malformed", None, true),
        (LegRole::Primary, "limit_rejected", None, true),
        (LegRole::Hedge, "submit_429", None, true),
        (LegRole::Hedge, "normal", Some("HTTP 429"), true),
        (LegRole::Primary, "normal", Some("HTTP 429"), true),
        (LegRole::Primary, "normal", Some("transport timeout"), false),
        (LegRole::Primary, "ok", None, false),
        (LegRole::Hedge, "normal", None, false),
    ] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        let port = if leg == LegRole::Primary { &p } else { &h };
        if let Some(reason) = error {
            port.push_outcome(SimOrderOutcome::SubmitError(reason.into()));
        }
        let (dir, journal) = temp_journal("ordinary_limit", T);
        let mut slot = PairBasisCoordinator::new(
            cfg,
            lose(&p, &h, fault),
            lose(&h, &p, fault),
            400.,
            20_000,
            Some(journal),
        )?;
        let result = slot
            .dispatch_leg(
                leg,
                OrderPurpose::Hedge,
                false,
                Decimal::new(2, 1),
                Decimal::from(100),
                OrderTimeInForce::Ioc,
                false,
                T,
                DispatchGate::None,
            )
            .await;
        assert_eq!(
            result.is_err(),
            error.is_some() || matches!(fault, "limit_malformed" | "prepare_header")
        );
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        slot.inherit_passive_limits(&mut budget);
        assert_eq!(
            budget.is_rate_limited(VenueKind::Arcus),
            limited && leg == LegRole::Primary,
            "{fault}"
        );
        for venue in [
            VenueKind::TradeXyz,
            VenueKind::Hyperliquid,
            VenueKind::Entropy,
        ] {
            assert_eq!(
                budget.is_rate_limited(venue),
                limited && leg == LegRole::Hedge,
                "{fault}"
            );
        }
        assert!(!budget.is_rate_limited(VenueKind::Bulk));
        if fault == "prepare_header" {
            assert!(p.submitted_orders().is_empty());
            assert_eq!(slot.journal.as_ref().unwrap().unresolved_count(), 0);
        } else if limited {
            assert_eq!(slot.journal.as_ref().unwrap().unresolved_count(), 1);
            if let Ok(ack) = result {
                assert_eq!(ack.status, VenueOrderStatus::UncertainTimeout);
                assert_eq!(ack.filled_qty, Decimal::ZERO);
            }
        }
        drop(slot);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}
