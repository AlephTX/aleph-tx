//! Adversarial post-fill position reads and pre-dispatch quote boundaries.
use super::*;
use crate::strategy::pair_basis::ShutdownBudget;
use std::time::Instant;

impl LostReply {
    // The request is still waiting for admission when the other leg
    // observes a throttle. Count only reads that actually reach the port.
    pub(super) async fn wait_for_peer_limit(&self, phase: &str) {
        if self.fault == "position_429"
            && phase == "defer_position"
            && self.inner.account_queries() == 2
        {
            // A concurrent 500 or stalled read may already be in flight.
            tokio::task::yield_now().await;
        }
        if self.fault == phase && (phase == "defer_book" || self.inner.account_queries() == 2) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_concurrent_books_stop_deferred_same_family_requests() -> Result<()> {
    paired_reads_after_limit("book_429", "defer_book").await
}

#[tokio::test(start_paused = true)]
async fn shutdown_concurrent_positions_stop_deferred_same_family_requests() -> Result<()> {
    paired_reads_after_limit("position_429", "defer_position").await
}

#[tokio::test(start_paused = true)]
async fn shutdown_concurrent_position_limit_wakes_stalled_sibling() -> Result<()> {
    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut pair = PairBasisCoordinator::new(
        cfg,
        lose(&p, &h, "position_429"),
        lose(&h, &p, "position_hang"),
        400.,
        20_000,
        None,
    )?;
    let start = ShutdownBudget::mono_now();
    let mut budget = ShutdownBudget::new(start);
    budget.set_recent_load((0, 0));
    assert!(pair.flatten_for_shutdown_in(T, &mut budget).await.is_err());
    assert_eq!((p.account_queries(), h.account_queries()), (3, 3));
    assert_eq!(ShutdownBudget::mono_now(), start);
    assert!(budget.is_rate_limited(VenueKind::Entropy));
    assert_eq!(
        (p.submitted_orders().len(), h.submitted_orders().len()),
        (1, 0)
    );
    Ok(())
}

async fn paired_reads_after_limit(limit: &'static str, deferred: &'static str) -> Result<()> {
    for independent in [true, false] {
        for primary_limited in [true, false] {
            let (mut cfg, _, h) = matched_pair()?;
            if independent {
                cfg.primary = spec(VenueKind::Arcus, "TEST-USD");
            }
            let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
            p.set_book(book(T, "100", "100.1"));
            p.set_position(Decimal::new(3, 1));
            h.set_position(Decimal::new(-3, 1));
            let (pf, hf, peer, limited) = if primary_limited {
                (limit, deferred, &h, &p)
            } else {
                (deferred, limit, &p, &h)
            };
            let mut pair = PairBasisCoordinator::new(
                cfg,
                lose(&p, &h, pf),
                lose(&h, &p, hf),
                400.,
                20_000,
                None,
            )?;
            let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
            budget.set_recent_load((0, 0));
            assert!(pair.flatten_for_shutdown_in(T, &mut budget).await.is_err());
            let position = limit == "position_429";
            assert_eq!(p.submitted_orders().len(), usize::from(position));
            assert!(h.submitted_orders().is_empty());
            assert!(budget.is_rate_limited(limited.spec().venue));
            assert_eq!(budget.is_rate_limited(peer.spec().venue), !independent);
            let calls = if position {
                peer.account_queries() - 2
            } else {
                peer.book_queries()
            };
            assert_eq!(calls, usize::from(independent), "{limit}/{primary_limited}");
        }
    }
    Ok(())
}

/// Exercise adapters with a contradictory typed result after the matcher filled.
pub(super) fn receive_429() -> Result<()> {
    let response = tokio_tungstenite::tungstenite::http::Response::builder()
        .status(429)
        .body(Vec::<u8>::new())?;
    crate::order_budget::rest_load::ArcusHttp::default().received(&response.into());
    Ok(())
}

pub(super) fn limited_ack(fault: &str, mut ack: VenueOrderResult) -> Result<VenueOrderResult> {
    if fault == "limit_header" {
        receive_429()?;
        return Ok(ack);
    }
    ack.reason = Some("HTTP 429 Too Many Requests".into());
    if fault == "limit_rejected" {
        ack.status = VenueOrderStatus::Rejected;
        ack.filled_qty = Decimal::ZERO;
        ack.exchange_order_id = None;
    } else if fault == "limit_malformed" {
        ack.client_order_id.push('x');
    }
    Ok(ack)
}

#[tokio::test]
async fn shutdown_contradictory_limit_never_closes_intent_or_unlocks_hedge() -> Result<()> {
    for fault in [
        "limit_header",
        "limit_filled",
        "limit_rejected",
        "limit_malformed",
        "lookup_limit_filled",
    ] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "TEST-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        budget.set_recent_load((0, 0));
        let (dir, j) = temp_journal("contradictory_limit", T);
        let mut slot =
            PairBasisCoordinator::new(cfg, lose(&p, &h, fault), h.clone(), 400., 20_000, Some(j))?;
        let result = slot.flatten_for_shutdown_in(T, &mut budget).await;
        let open = slot.journal.as_ref().unwrap().unresolved_count();
        let submissions = (p.submitted_orders().len(), h.submitted_orders().len());
        let filled = p.position().is_zero();
        // The final snapshot cannot serve as a substitute for the disputed terminal.
        h.set_position(Decimal::ZERO);
        let verified = slot.finalize_clean_shutdown_verification(
            T + 1,
            (Ok(0), Ok(0)),
            (p.fetch_account(T + 1).await, h.fetch_account(T + 1).await),
        );
        drop(slot);
        let restart = ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl"));
        std::fs::remove_dir_all(dir)?;
        assert_eq!(submissions, (1, 0), "{fault}");
        assert!(filled && result.is_err() && verified.is_err(), "{fault}");
        assert!(budget.is_rate_limited(VenueKind::Arcus), "{fault}");
        assert!(!budget.is_rate_limited(VenueKind::TradeXyz), "{fault}");
        assert_eq!(open, 1, "{fault}");
        assert!(
            restart
                .unwrap_err()
                .to_string()
                .contains("unresolved intents (1)")
        );
    }
    Ok(())
}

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
    for prepared in [false, true] {
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());

        let (mut cfg1, _, h1) = matched_pair()?;
        cfg1.primary = spec(VenueKind::Arcus, "NVDA-USD");
        cfg1.primary.settlement_currency = None;
        let p1 = SimVenuePort::new(cfg1.primary.clone(), 200.)?;
        p1.set_book(book(T, "100", "100.1"));
        p1.set_position(Decimal::ZERO);
        h1.set_position(Decimal::new(-3, 1));
        let mut first =
            PairBasisCoordinator::new(cfg1, p1.clone(), lose(&h1, &p1, "ok"), 400., 20_000, None)?;
        if prepared {
            // No unexpected position change. A prior slot met a limit
            // after this round had verified both legs.
            first
                .core
                .reconcile_positions(p1.position(), h1.position(), T, T, T);
            let cancels = first.cancel_orders_for_shutdown(T, None).await;
            let accounts = first.fetch_accounts_for_shutdown(T, None).await;
            budget.rate_limited(VenueKind::Arcus);
            let (sent, result) = first
                .flatten_prepared_in(T, &cancels, &accounts, &mut budget)
                .await;
            let err = result.expect_err("joint read must fail before starting");
            assert!(sent);
            assert!(
                format!("{err:#}").contains("shutdown read budget exhausted"),
                "unexpected error: {err:#}"
            );
            assert_eq!(h1.submitted_orders().len(), 1);
            // No second cancel or post-terminal joint read started.
            assert_eq!((p1.account_queries(), h1.account_queries()), (1, 1));
            assert_eq!((p1.cancel_calls(), h1.cancel_calls()), (1, 1));
        } else {
            // With no prior sweep the presumed-flat leg is unproved. Never
            // manufacture certainty by re-querying the fenced domain.
            budget.rate_limited(VenueKind::Arcus);
            assert!(first.flatten_for_shutdown_in(T, &mut budget).await.is_err());
            assert_eq!((p1.account_queries(), p1.cancel_calls()), (0, 0));
            assert_eq!((h1.account_queries(), h1.cancel_calls()), (2, 1));
            assert!(h1.submitted_orders().is_empty());
            assert_eq!(h1.position(), Decimal::new(-3, 1));
        }
        assert!(p1.submitted_orders().is_empty());
        assert!(budget.is_rate_limited(VenueKind::Arcus));
        assert!(!budget.is_rate_limited(VenueKind::TradeXyz));

        // A healthy sibling HL-only pair must NOT be rate-limited by Arcus's pre-start refusal.
        let (cfg2, p2, h2) = matched_pair()?;
        p2.set_position(Decimal::new(3, 1));
        h2.set_position(Decimal::new(-3, 1));
        let mut second =
            PairBasisCoordinator::new(cfg2, p2.clone(), h2.clone(), 400., 20_000, None)?;
        second.flatten_for_shutdown_in(T, &mut budget).await?;
        assert_eq!(
            (p2.submitted_orders().len(), h2.submitted_orders().len()),
            (1, 1)
        );
        assert_eq!(
            (p2.position(), h2.position()),
            (Decimal::ZERO, Decimal::ZERO)
        );
        second.verify_clean_shutdown(T + 1).await?;
    }
    Ok(())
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

#[tokio::test]
async fn shutdown_excess_separates_local_capacity_from_a_shared_family_fence() -> Result<()> {
    for (fault, pp, hh, prepared, want_p, want_h) in [
        ("pressure", 4, -2, false, 1, 0),
        ("pressure", 2, -4, false, 0, 1),
        ("joint_429", 4, -2, false, 0, 0),
        // Without prior snapshots neither side's apparent excess is proven.
        ("arcus_429", 4, -2, false, 0, 0),
        ("arcus_429", 2, -4, false, 0, 0),
        ("hl_429", 4, -2, false, 0, 0),
        ("hl_429", 2, -4, false, 0, 0),
        // Prior authoritative proof permits only the healthy side's excess.
        ("arcus_429", 4, -2, true, 0, 0),
        ("arcus_429", 2, -4, true, 0, 1),
        ("hl_429", 4, -2, true, 1, 0),
        ("hl_429", 2, -4, true, 0, 0),
    ] {
        let (mut cfg, _, h) = matched_pair()?;
        if matches!(fault, "arcus_429" | "hl_429") {
            cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
        }
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(pp, 1));
        h.set_position(Decimal::new(hh, 1));
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        budget.set_recent_load((0, 0));
        let bad = if fault == "joint_429" {
            "book_429"
        } else {
            "normal"
        };
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), lose(&h, &p, bad), 400., 20_000, None)?;
        let prior = if prepared {
            // The verified current quantities agree with the held pair.
            // Unconfirmed changes are covered separately below.
            c.core
                .reconcile_positions(p.position(), h.position(), T, T, T);
            Some((
                c.cancel_orders_for_shutdown(T, None).await,
                c.fetch_accounts_for_shutdown(T, None).await,
            ))
        } else {
            None
        };
        match fault {
            "pressure" => budget.set_recent_load((889, 0)),
            "arcus_429" => budget.rate_limited(VenueKind::Arcus),
            "hl_429" => budget.rate_limited(VenueKind::TradeXyz),
            _ => {}
        }
        let result = if let Some((cancels, accounts)) = prior {
            c.flatten_prepared_in(T, &cancels, &accounts, &mut budget)
                .await
                .1
        } else {
            c.flatten_for_shutdown_in(T, &mut budget).await
        };
        assert!(result.is_err());
        if matches!(fault, "arcus_429" | "hl_429") {
            let fenced = if fault == "arcus_429" { &p } else { &h };
            assert_eq!(fenced.cancel_calls(), usize::from(prepared));
            assert_eq!(fenced.account_queries(), usize::from(prepared));
        }
        assert_eq!(
            (p.submitted_orders().len(), h.submitted_orders().len()),
            (want_p, want_h),
            "{fault}"
        );
        if want_p + want_h > 0 {
            assert_eq!(p.position(), -h.position());
        } else {
            assert_eq!(
                (p.position(), h.position()),
                (Decimal::new(pp, 1), Decimal::new(hh, 1))
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_lookup_stalled_429_keeps_intent_pending_and_fences_later_arcus() -> Result<()> {
    let (mut cfg, _, h) = matched_pair()?;
    cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
    let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
    p.set_book(book(T, "100", "100.1"));
    p.set_position(Decimal::new(2, 1));
    h.set_position(Decimal::new(-2, 1));
    let mut budget = ShutdownBudget::new(std::time::Instant::now());
    budget.set_recent_load((0, 0));
    let (dir, j) = temp_journal("lookup_limit", T);
    let mut slot = PairBasisCoordinator::new(
        cfg,
        lose(&p, &h, "lookup_429_stall"),
        h.clone(),
        400.,
        20_000,
        Some(j),
    )?;
    let err = slot
        .flatten_for_shutdown_in(T, &mut budget)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("shutdown lookup rate limited"));
    assert_eq!(p.submitted_orders().len(), 1);
    assert!(h.submitted_orders().is_empty());
    assert_eq!(slot.journal.as_ref().unwrap().unresolved_count(), 1);
    assert!(budget.is_rate_limited(VenueKind::Arcus));
    assert!(!budget.is_rate_limited(VenueKind::TradeXyz));
    drop(slot);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn shutdown_unexpected_excess_needs_confirmation_even_with_a_prior_sweep() -> Result<()> {
    for (pp, hh) in [(0, -3), (2, -4), (4, -2), (2, 0)] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(pp, 1));
        h.set_position(Decimal::new(hh, 1));
        for venue in [VenueKind::Arcus, VenueKind::TradeXyz] {
            let mut c =
                PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 400., 20_000, None)?;
            let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
            let cancels = c.cancel_orders_for_shutdown(T, None).await;
            let accounts = c.fetch_accounts_for_shutdown(T, None).await;
            let reads = (p.account_queries(), h.account_queries());
            budget.rate_limited(venue);
            let (sent, result) = c
                .flatten_prepared_in(T, &cancels, &accounts, &mut budget)
                .await;
            assert!(!sent && result.is_err() && c.is_halted());
            assert!(c.has_pending_position_confirmation());
            assert_eq!(reads, (p.account_queries(), h.account_queries()));
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        }
    }
    Ok(())
}
