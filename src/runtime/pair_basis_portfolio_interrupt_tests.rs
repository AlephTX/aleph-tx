//! Isolated checks of the handoff from a normal held-slot recheck to a guarded stop.
use super::*;
use crate::runtime::app_harness::ShutdownLatch;
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournal;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Phase {
    Cold,
    Completed,
    Between,
    Midway,
}

async fn interrupted(phase: Phase) -> Result<(usize, usize, usize)> {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let temporary = std::env::temp_dir().join(format!("interrupt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&temporary)?;
    let mut coords = Vec::new();
    let mut ports = Vec::new();
    for (i, (base, p, h)) in build_38_slot_portfolio(shared.clone())
        .into_iter()
        .enumerate()
    {
        let path = temporary.join(format!("journal-{i}.jsonl"));
        let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
        journal.write_session_start(
            "pair_basis",
            "test",
            "interrupt",
            JournalNs(T0 * 1_000_000),
        )?;
        p.sim.set_position(d("0.20"));
        h.sim.set_position(d("-0.20"));
        let mut c = PairBasisCoordinator::new_for_portfolio(
            base.config().clone(),
            p.clone(),
            h.clone(),
            1000.,
            utc_day_from_ms(T0),
            Some(journal),
            OrderIdentityScope::portfolio("interrupt"),
        )?;
        if phase != Phase::Cold {
            c.reconcile_from_venues(T0).await?;
        }
        coords.push(c);
        ports.push((p, h));
    }
    let stop = ShutdownLatch::new();
    let mut tele = telemetry::PortfolioTelemetry::from_env("interrupt_test", T0);
    let mut sweep = reconcile::ReconcileSweepState::default();
    if phase != Phase::Cold {
        let mut polls = 0;
        let step = sweep
            .advance(
                &mut coords,
                &mut tele,
                || T0 + 1,
                || {
                    polls += 1;
                    if matches!((phase, polls), (Phase::Between, 39) | (Phase::Midway, 20)) {
                        stop.trigger();
                    }
                    stop.is_triggered()
                },
            )
            .await;
        assert!(step.first_err.is_none() && !step.rate_limited && !step.halted);
        assert_eq!(step.completed, phase == Phase::Completed);
        assert_eq!(stop.is_triggered(), phase != Phase::Completed);
    }
    if !stop.is_triggered() {
        stop.trigger();
    }
    let pending = coords
        .iter()
        .filter(|c| c.has_pending_position_confirmation())
        .count();
    assert_eq!(
        pending,
        match phase {
            Phase::Between => 38,
            Phase::Midway => 19,
            _ => 0,
        }
    );
    let (reports, errors) = reconcile::shutdown_and_verify_portfolio_observed(
        &mut coords,
        sweep.last_verify_fence(),
        || T0 + 2,
        stop.shutdown_start(),
        Some(&tele),
        false,
        38,
    )
    .await;
    let live = ports
        .iter()
        .filter(|(p, h)| !p.sim.position().is_zero() || !h.sim.position().is_zero())
        .count();
    let mut submitted = 0;
    for (p, h) in &ports {
        let mut orders = p.sim.submitted_orders();
        orders.extend(h.sim.submitted_orders());
        assert!(orders.iter().all(|o| o.reduce_only));
        submitted += orders.len();
    }
    let clean = reports.iter().filter(|r| r.clean_shutdown_verified).count();
    assert_eq!(38 - clean, errors.len());
    drop(coords);
    let restartable = (0..38)
        .filter(|i| {
            ExecutionJournal::check_clean_restart(&temporary.join(format!("journal-{i}.jsonl")))
                .is_ok()
        })
        .count();
    assert_eq!(clean, restartable);
    std::fs::remove_dir_all(temporary)?;
    eprintln!(
        "exercise_only phase={phase:?} pending={pending} submitted={submitted} clean={clean} residual_pairs={live}"
    );
    Ok((submitted, clean, live))
}

#[tokio::test]
async fn shutdown_interrupt_between_held_read_rounds() -> Result<()> {
    assert_eq!(interrupted(Phase::Between).await?, (76, 38, 0));
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupt_midway_through_held_read_round() -> Result<()> {
    assert_eq!(interrupted(Phase::Midway).await?, (76, 38, 0));
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupt_cold_start_and_completed_sweep_controls() -> Result<()> {
    for phase in [Phase::Cold, Phase::Completed] {
        assert_eq!(interrupted(phase).await?, (76, 38, 0));
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupt_never_releases_skip_or_conflicting_reads() -> Result<()> {
    for fault in [
        "prior_skip",
        "later_skip",
        "error_429",
        "cooldown",
        "non_authoritative",
        "cancelled",
        "first_changed",
        "second_changed",
        "clock_back",
        "no_journal",
        "unresolved",
    ] {
        let shared = Arc::new(SharedVenueFenceBook::default());
        let (base, p, h) = build_38_slot_portfolio(shared.clone()).remove(15);
        let temporary =
            std::env::temp_dir().join(format!("interrupt-reject-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&temporary)?;
        let path = temporary.join("journal.jsonl");
        let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
        journal.write_session_start(
            "pair_basis",
            "test",
            "interrupt",
            JournalNs(T0 * 1_000_000),
        )?;
        if fault == "unresolved" {
            journal.append(
                &aleph_exec::journal::ExecutionJournalRecord::IntentPendingCreate {
                    client_id: "earlier".into(),
                    market_id: 42,
                    venue: "arcus".into(),
                    side: "buy".into(),
                    qty: "0.2".into(),
                    price: "100".into(),
                    journal_ns: JournalNs(T0 * 1_000_000),
                    kind: None,
                },
            )?;
        }
        p.sim.set_position(d("0.20"));
        h.sim.set_position(d("-0.20"));
        let mut c = PairBasisCoordinator::new_for_portfolio(
            base.config().clone(),
            p.clone(),
            h.clone(),
            1000.,
            utc_day_from_ms(T0),
            (fault != "no_journal").then_some(journal),
            OrderIdentityScope::portfolio("interrupt"),
        )?;
        c.reconcile_from_venues(T0).await?;
        let mut tele = telemetry::PortfolioTelemetry::from_env("interrupt_negative", T0);
        match fault {
            "prior_skip" => c.mark_reconcile_unverified(),
            "error_429" => shared.set_fail_429("arcus", true),
            "first_changed" => {
                p.inject_read1_glitch(d("0.10"));
                h.inject_read1_glitch(d("-0.10"));
            }
            _ => {}
        }
        let mut sweep = reconcile::ReconcileSweepState::default();
        let mut polls = 0;
        let step = sweep
            .advance(
                std::slice::from_mut(&mut c),
                &mut tele,
                || T0 + 1,
                || {
                    polls += 1;
                    polls > 1
                },
            )
            .await;
        assert_eq!(step.rate_limited, fault == "error_429");
        assert!(c.has_pending_position_confirmation(), "{fault}");
        match fault {
            "later_skip" => c.mark_reconcile_unverified(),
            "cooldown" => {
                tele.record_venue_error("arcus", true, true, T0 + 1);
            }
            "non_authoritative" => p.sim.set_authoritative_account(false),
            "cancelled" => p.sim.set_open_orders(1),
            "second_changed" => h.inject_read1_glitch(Decimal::ZERO),
            _ => {}
        }
        let now = if fault == "clock_back" { T0 } else { T0 + 2 };
        let (reports, errs) = reconcile::shutdown_and_verify_portfolio_since(
            std::slice::from_mut(&mut c),
            sweep.last_verify_fence(),
            || now,
            Instant::now(),
            Some(&tele),
        )
        .await;
        assert_eq!(errs.len(), 1, "{fault}");
        assert!(
            !reports[0].clean_shutdown_verified && c.has_pending_position_confirmation(),
            "{fault}"
        );
        assert!(
            p.sim.submitted_orders().is_empty() && h.sim.submitted_orders().is_empty(),
            "{fault}"
        );
        assert_eq!(
            (p.sim.position(), h.sim.position()),
            (d("0.20"), d("-0.20")),
            "{fault}"
        );
        drop(c);
        assert!(
            ExecutionJournal::check_clean_restart(&path).is_err(),
            "{fault}"
        );
        std::fs::remove_dir_all(temporary)?;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_interrupt_expired_arcus_cooldown_does_not_restore_sibling_read() -> Result<()> {
    // A and B share Arcus. C is an independent TradeXYZ/Entropy pair.
    interrupted_domain_error([15, 16, 0], "arcus", true, [false, false, true]).await
}

#[tokio::test]
async fn shutdown_interrupt_plain_read_error_does_not_add_a_write_fence() -> Result<()> {
    interrupted_domain_error([15, 16, 0], "arcus", false, [false, false, true]).await
}

#[tokio::test]
async fn shutdown_interrupt_hl_family_failure_invalidates_earlier_and_later_reads() -> Result<()> {
    // B's Entropy error is in the same upstream domain as A's and C's
    // TradeXYZ legs, even though neither uses the exact failing venue.
    interrupted_domain_error([15, 0, 16], "entropy", true, [false; 3]).await
}

async fn interrupted_domain_error(
    indices: [usize; 3],
    venue: &'static str,
    limited: bool,
    expected_clean: [bool; 3],
) -> Result<()> {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let temporary = std::env::temp_dir().join(format!("interrupt-domain-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&temporary)?;
    let portfolio = build_38_slot_portfolio(shared.clone());
    let mut coords = Vec::new();
    for i in indices {
        let (base, p, h) = &portfolio[i];
        let mut journal =
            ExecutionJournal::open_and_check_restart(&temporary.join(format!("slot-{i}.jsonl")))?;
        journal.write_session_start(
            "pair_basis",
            "test",
            "interrupt",
            JournalNs(T0 * 1_000_000),
        )?;
        p.sim.set_position(d("0.20"));
        h.sim.set_position(d("-0.20"));
        let mut c = PairBasisCoordinator::new_for_portfolio(
            base.config().clone(),
            p.clone(),
            h.clone(),
            1000.,
            utc_day_from_ms(T0),
            Some(journal),
            OrderIdentityScope::portfolio("interrupt"),
        )?;
        c.reconcile_from_venues(T0).await?;
        coords.push(c);
    }
    let mut tele = telemetry::PortfolioTelemetry::from_env("interrupt_domain", T0);
    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut polls = 0;
    let step = sweep
        .advance(
            &mut coords,
            &mut tele,
            || T0 + 1,
            || {
                polls += 1;
                if polls == 2 && limited {
                    shared.set_fail_429(venue, true);
                } else if polls == 2 {
                    portfolio[indices[1]].1.sim.fail_next_account_queries(1);
                }
                polls == 4
            },
        )
        .await;
    assert!(!step.completed && !step.halted && sweep.is_active());
    assert_eq!(step.rate_limited, limited);
    assert!(coords.iter().all(|c| c.has_pending_position_confirmation()));
    // Time passing during an interrupted sweep must not validate its old
    // first reads. It also must not invent a new shutdown write fence.
    let now = T0 + 2_002;
    assert!(tele.venue_in_cooldown(venue, T0 + 1) && !tele.venue_in_cooldown(venue, now));
    let (reports, errors) = reconcile::shutdown_and_verify_portfolio_since(
        &mut coords,
        sweep.last_verify_fence(),
        || now,
        Instant::now(),
        Some(&tele),
    )
    .await;
    let pending: Vec<_> = coords
        .iter()
        .map(|c| c.has_pending_position_confirmation())
        .collect();
    drop(coords);
    let restartable = indices.map(|i| {
        ExecutionJournal::check_clean_restart(&temporary.join(format!("slot-{i}.jsonl"))).is_ok()
    });
    std::fs::remove_dir_all(temporary)?;
    let writes = indices.map(|i| {
        let (_, p, h) = &portfolio[i];
        p.sim.submitted_orders().len() + h.sim.submitted_orders().len()
    });
    assert_eq!(
        writes,
        expected_clean.map(|clean| if clean { 2 } else { 0 })
    );
    assert!(shared.acct_round_count(venue) > 0);
    assert!(shared.cancel_rounds.lock().unwrap().contains_key(venue));
    assert_eq!(restartable, expected_clean);
    assert_eq!(pending, expected_clean.map(|clean| !clean));
    assert_eq!(reports.len(), expected_clean.len());
    assert_eq!(
        errors.len(),
        expected_clean.iter().filter(|ok| !**ok).count()
    );
    for (report, clean) in reports.iter().zip(expected_clean) {
        assert_eq!(report.clean_shutdown_verified, clean);
    }
    Ok(())
}
