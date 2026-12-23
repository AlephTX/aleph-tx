//! Adversarial post-fill position reads and pre-dispatch quote boundaries.
use super::*;
use crate::strategy::pair_basis::ShutdownBudget;
use std::time::Instant;

#[tokio::test]
async fn shutdown_joint_errors_cannot_hide_rate_limit_from_next_slot() -> Result<()> {
    for (primary, hedge, fenced) in [
        ("position_500", "position_429", true),
        ("position_429", "position_500", true),
        ("position_hang", "position_429", true),
        ("position_429", "position_hang", true),
        ("position_500", "normal", false),
        ("normal", "book_429", true),
    ] {
        let mut budget = ShutdownBudget::new(Instant::now());
        let (cfg, p, h) = matched_pair()?;
        let pos = Decimal::new(3, 1);
        p.set_position(pos);
        h.set_position(-pos);
        let mut first = PairBasisCoordinator::new(
            cfg,
            lose(&p, &h, primary),
            lose(&h, &p, hedge),
            400.,
            20_000,
            None,
        )?;
        assert!(first.flatten_for_shutdown_in(T, &mut budget).await.is_err());
        assert_eq!(p.submitted_orders().len(), usize::from(hedge != "book_429"));
        assert!(h.submitted_orders().is_empty());
        if hedge != "book_429" {
            assert_eq!((p.account_queries(), h.account_queries()), (3, 3));
        }
        assert!(first.verify_clean_shutdown(T + 1).await.is_err());
        let (cfg, p, h) = matched_pair()?;
        p.set_position(-pos);
        h.set_position(pos);
        let mut second = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
        let res = second.flatten_for_shutdown_in(T, &mut budget).await;
        assert_eq!(res.is_err(), fenced, "{primary}/{hedge}: {res:?}");
        assert_eq!(p.submitted_orders().len(), usize::from(!fenced));
        assert_eq!(h.submitted_orders().len(), usize::from(!fenced));
        assert_eq!(h.position() + p.position(), Decimal::ZERO);
        assert_eq!(second.verify_clean_shutdown(T + 1).await.is_err(), fenced);
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_paired_invalid_book_never_breaks_hedge_but_keeps_healthy_excess() -> Result<()> {
    for primary_bad in [false, true] {
        for change in [
            "receipt",
            "source",
            "future_rx",
            "future_src",
            "cross",
            "empty",
        ] {
            for excess in [0, 2] {
                let (cfg, p, h) = matched_pair()?;
                let (bad, good) = if primary_bad { (&p, &h) } else { (&h, &p) };
                let mut invalid = book(T, "100", "100.1");
                match change {
                    "receipt" => invalid.receipt_ms = T - 5001,
                    "source" => invalid.source_ms = T - 10001,
                    "future_rx" => invalid.receipt_ms = T + 1000,
                    "future_src" => invalid.source_ms = T + 5001,
                    "cross" => invalid.bid_px = invalid.ask_px + Decimal::ONE,
                    "empty" => invalid.ask_sz = Decimal::ZERO,
                    _ => unreachable!(),
                }
                bad.set_book(invalid);
                bad.set_position(Decimal::new(-2, 1));
                good.set_position(Decimal::new(2 + excess, 1));
                let mut c =
                    PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
                assert!(c.flatten_for_shutdown(T).await.is_err(), "{change}");
                assert!(bad.submitted_orders().is_empty());
                assert_eq!(good.submitted_orders().len(), usize::from(excess > 0));
                assert_eq!(good.position(), Decimal::new(2, 1));
                assert_eq!(bad.position(), -good.position());
                assert!(c.verify_clean_shutdown(T + 1).await.is_err());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_price_expiry_during_prepare_or_normal_ack() -> Result<()> {
    for fault in ["normal", "slow_prepare", "slow_ack", "slow_stale"] {
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        // 300 ms remaining in only one of the two time dimensions.
        let mut quote = book(T, "100", "100.1");
        if fault == "slow_ack" {
            quote.source_ms = T - 9700;
        } else {
            quote.receipt_ms = T - 4700;
            quote.source_ms = T - 4700;
        }
        h.set_book(quote);
        let mut c =
            PairBasisCoordinator::new(cfg, lose(&p, &h, fault), h.clone(), 400., 20_000, None)?;
        let result = c.flatten_for_shutdown(T).await;
        let flat = matches!(fault, "normal" | "slow_ack");
        assert_eq!(result.is_ok(), flat, "{fault}: {result:?}");
        assert_eq!(
            p.submitted_orders().len(),
            usize::from(fault != "slow_prepare")
        );
        assert_eq!(
            h.book_queries(),
            if matches!(fault, "slow_ack" | "slow_stale") {
                2
            } else {
                1
            }
        );
        assert_eq!(h.submitted_orders().len(), usize::from(flat));
        if fault == "slow_ack" {
            assert!(h.submitted_orders()[0].limit_price > Decimal::from(105));
        }
        assert_eq!(c.verify_clean_shutdown(T + 500).await.is_ok(), flat);
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_hedge_reprice_uses_standby_budget_after_slow_leg1_proof() -> Result<()> {
    // Leg-1 proof consumes ~680 ms of its 750 ms half; Leg-2 reprice takes 160 ms.
    // Releasing standby before repricing keeps Leg-2 from timing out and stranding naked exposure.
    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut c = PairBasisCoordinator::new(
        cfg,
        lose(&p, &h, "slow_proof"),
        lose(&h, &p, "slow_reprice"),
        400.,
        20_000,
        None,
    )?;
    let mut budget = ShutdownBudget::new(Instant::now());
    c.flatten_for_shutdown_in(T, &mut budget).await?;
    assert_eq!(p.submitted_orders().len(), 1);
    assert_eq!(h.submitted_orders().len(), 1);
    assert_eq!(h.book_queries(), 2);
    assert_eq!((p.position(), h.position()), (Decimal::ZERO, Decimal::ZERO));
    c.verify_clean_shutdown(T + 1_000).await
}

#[tokio::test]
async fn shutdown_single_leg_probe_respects_final_sweep_reserve() -> Result<()> {
    for (recent, expect_ok) in [((1073, 1333), false), ((900, 900), true)] {
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::ZERO);
        let mut c =
            PairBasisCoordinator::new(cfg, lose(&p, &h, "ok"), h.clone(), 400., 20_000, None)?;
        let mut budget = ShutdownBudget::new(Instant::now());
        budget.set_recent_load(recent);
        let res = c.flatten_for_shutdown_in(T, &mut budget).await;
        assert_eq!(res.is_ok(), expect_ok, "recent={recent:?}: {res:?}");
        if !expect_ok {
            assert!(
                format!("{:#}", res.unwrap_err()).contains("insufficient recent REST headroom")
            );
            assert_eq!(p.account_queries(), 2);
        } else {
            assert_eq!(p.position(), Decimal::ZERO);
            c.verify_clean_shutdown(T + 1).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_pre_start_probe_refusal_does_not_rate_limit_healthy_venue() -> Result<()> {
    let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
    budget.rate_limited(VenueKind::Arcus);

    let (mut cfg1, _, h1) = matched_pair()?;
    cfg1.primary = spec(VenueKind::Arcus, "NVDA-USD");
    cfg1.primary.settlement_currency = None;
    let p1 = SimVenuePort::new(cfg1.primary.clone(), 200.)?;
    p1.set_book(book(T, "100", "100.1"));
    p1.set_position(Decimal::ZERO);
    h1.set_position(Decimal::new(-3, 1));
    let mut first =
        PairBasisCoordinator::new(cfg1, p1.clone(), lose(&h1, &p1, "ok"), 400., 20_000, None)?;
    let err = first
        .flatten_for_shutdown_in(T, &mut budget)
        .await
        .expect_err(
            "Arcus read budget is exhausted so post-terminal joint read must fail pre-start",
        );
    assert!(
        format!("{err:#}").contains("shutdown read budget exhausted"),
        "unexpected error: {err:#}"
    );
    assert_eq!(h1.submitted_orders().len(), 1);
    // p1 was flat (1 prep read) and h1 was open (2 prep reads); neither leg's
    // post-terminal position read should have started.
    assert_eq!((p1.account_queries(), h1.account_queries()), (1, 2));

    // A healthy sibling HL-only pair must NOT be rate-limited by Arcus's pre-start refusal.
    let (cfg2, p2, h2) = matched_pair()?;
    p2.set_position(Decimal::new(3, 1));
    h2.set_position(Decimal::new(-3, 1));
    let mut second = PairBasisCoordinator::new(cfg2, p2.clone(), h2.clone(), 400., 20_000, None)?;
    second.flatten_for_shutdown_in(T, &mut budget).await?;
    assert_eq!(
        (p2.submitted_orders().len(), h2.submitted_orders().len()),
        (1, 1)
    );
    assert_eq!(
        (p2.position(), h2.position()),
        (Decimal::ZERO, Decimal::ZERO)
    );
    second.verify_clean_shutdown(T + 1).await
}

#[tokio::test]
async fn shutdown_pre_send_local_abort_does_not_burn_shared_budget_or_mark_sent() -> Result<()> {
    let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
    let ok_cancel = || (Ok(0), Ok(0));
    let ok_acct = |pos: Decimal| VenueAccountState {
        equity_usd: 200.0,
        available_margin_usd: 200.0,
        position_qty: pos,
        open_orders_count: 0,
        observed_at_ms: T,
        is_authoritative: true,
    };

    for i in 0..2 {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary.settlement_currency = Some("USDG".to_owned());
        cfg.max_order_usd = 45.05;
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let (dir, journal) = temp_journal(&format!("presend_{i}"), T);
        let mut c = PairBasisCoordinator::new(
            cfg,
            lose(&p, &h, "wire_cap"),
            h.clone(),
            400.,
            20_000,
            Some(journal),
        )?;
        let (sent, res) = c
            .flatten_prepared_in(
                T,
                &ok_cancel(),
                &(
                    Ok(ok_acct(Decimal::new(3, 1))),
                    Ok(ok_acct(Decimal::new(-3, 1))),
                ),
                &mut budget,
            )
            .await;
        assert!(!sent, "local pre-send cap reject must not mark sent");
        assert!(res.is_err());
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        assert_eq!(c.journal.as_ref().unwrap().unresolved_count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    // Two pre-send rejects must NOT have exhausted the 3000ms shared proof budget.
    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut healthy = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
    let (sent, res) = healthy
        .flatten_prepared_in(
            T,
            &ok_cancel(),
            &(
                Ok(ok_acct(Decimal::new(3, 1))),
                Ok(ok_acct(Decimal::new(-3, 1))),
            ),
            &mut budget,
        )
        .await;
    assert!(sent);
    res?;
    assert_eq!((p.position(), h.position()), (Decimal::ZERO, Decimal::ZERO));
    healthy.verify_clean_shutdown(T + 1).await
}

#[tokio::test(start_paused = true)]
async fn shutdown_paused_clock_past_write_deadline_fails_before_send_without_marking_sent()
-> Result<()> {
    let start = ShutdownBudget::mono_now();
    let mut budget = ShutdownBudget::new(start);
    tokio::time::advance(std::time::Duration::from_secs(31)).await;

    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
    let acct = |pos: Decimal| VenueAccountState {
        equity_usd: 200.0,
        available_margin_usd: 200.0,
        position_qty: pos,
        open_orders_count: 0,
        observed_at_ms: T,
        is_authoritative: true,
    };
    let (sent, res) = c
        .flatten_prepared_in(
            T,
            &(Ok(0), Ok(0)),
            &(Ok(acct(Decimal::new(3, 1))), Ok(acct(Decimal::new(-3, 1)))),
            &mut budget,
        )
        .await;
    assert!(!sent, "pre-deadline refusal must not mark sent");
    assert!(
        format!("{:#}", res.expect_err("past write_until must refuse"))
            .contains("shutdown dispatch deadline")
    );
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn shutdown_buggy_port_ignoring_pre_send_abort_fails_closed_and_fences_429() -> Result<()> {
    struct IgnoreAbortPort {
        inner: SimVenuePort,
        return_429: bool,
    }
    #[async_trait]
    impl VenuePort for IgnoreAbortPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.inner.spec()
        }
        async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
            self.inner.fetch_book(now).await
        }
        async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
            self.inner.fetch_account(now).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.inner.cancel_all().await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.inner.submit_order(req).await
        }
        async fn submit_with_journal(
            &self,
            req: &VenueOrderReq,
            before: &mut BeforeSend<'_>,
        ) -> Result<VenueOrderResult> {
            let mut wire = req.clone();
            wire.limit_price = Decimal::from(150);
            // Intentionally swallow before_send's LocalPreSendAbort error.
            let _ = before(&wire, Some(42));
            if self.return_429 {
                bail!("synthetic HTTP 429");
            }
            self.inner.submit_order(&wire).await
        }
    }

    let ok_acct = |pos: Decimal| VenueAccountState {
        equity_usd: 200.0,
        available_margin_usd: 200.0,
        position_qty: pos,
        open_orders_count: 0,
        observed_at_ms: T,
        is_authoritative: true,
    };

    for return_429 in [false, true] {
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary.settlement_currency = Some("USDG".to_owned());
        cfg.max_order_usd = 45.05;
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let mut c = PairBasisCoordinator::new(
            cfg,
            IgnoreAbortPort {
                inner: p.clone(),
                return_429,
            },
            h.clone(),
            400.,
            20_000,
            None,
        )?;
        let (sent, res) = c
            .flatten_prepared_in(
                T,
                &(Ok(0), Ok(0)),
                &(
                    Ok(ok_acct(Decimal::new(3, 1))),
                    Ok(ok_acct(Decimal::new(-3, 1))),
                ),
                &mut budget,
            )
            .await;
        assert!(sent, "buggy port ignoring pre-send abort must mark sent");
        assert!(
            format!("{:#}", res.expect_err("must fail closed"))
                .contains("shutdown dispatch evidence inconsistent")
        );

        // When the buggy wire attempt hit 429, the next HL pair must be fenced.
        let (cfg2, p2, h2) = matched_pair()?;
        p2.set_position(Decimal::new(3, 1));
        h2.set_position(Decimal::new(-3, 1));
        let mut next = PairBasisCoordinator::new(cfg2, p2.clone(), h2.clone(), 400., 20_000, None)?;
        let (_, res2) = next
            .flatten_prepared_in(
                T,
                &(Ok(0), Ok(0)),
                &(
                    Ok(ok_acct(Decimal::new(3, 1))),
                    Ok(ok_acct(Decimal::new(-3, 1))),
                ),
                &mut budget,
            )
            .await;
        assert_eq!(res2.is_err(), return_429);
        assert_eq!(p2.submitted_orders().len(), usize::from(!return_429));
    }
    Ok(())
}
