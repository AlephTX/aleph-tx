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
