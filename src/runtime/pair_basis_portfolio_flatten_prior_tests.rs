//! The new recovery must not spend a previous stop's partial evidence.
use super::*;
use crate::runtime::venue_port::adapters::SimOrderOutcome;

pub(super) fn inject_inventory_fault(port: &Port, snap: &mut VenueAccountState) -> Result<()> {
    match (port.fault, port.sim.account_queries()) {
        ("initial-open", 1) | ("confirmed-open", 2) => snap.open_orders_count = 1,
        ("initial-weak", 1) | ("confirmed-weak", 2) => snap.is_authoritative = false,
        ("initial-error", 1) => anyhow::bail!("synthetic account read failed"),
        ("sub-lot", _) => snap.position_qty = Decimal::new(-10001, 5),
        ("changed-side", 2) => snap.position_qty = -snap.position_qty,
        ("changed-qty", 2) => snap.position_qty /= Decimal::from(2),
        ("changed-flat", 2) => snap.position_qty = Decimal::ZERO,
        _ => {}
    }
    Ok(())
}

type Slot = (PairBasisConfig, Port, Port);

fn inventory() -> Result<(PairPortfolioFlattenOptions, Vec<Slot>)> {
    seeded_inventory(None)
}

fn seeded_inventory(
    emergency: Option<&'static str>,
) -> Result<(PairPortfolioFlattenOptions, Vec<Slot>)> {
    let state_dir = std::env::temp_dir().join(format!("inventory-{}", uuid::Uuid::new_v4()));
    let mut slots = (0..37)
        .map(|i| slot(&format!("TEST{i}"), i >= 15, "ok"))
        .collect::<Result<Vec<_>>>()?;
    for (_, p, h) in &slots[..15] {
        p.sim.set_position(Decimal::ZERO);
        h.sim.set_position(Decimal::ZERO);
    }
    let last = slot("NVDA", true, emergency.unwrap_or("terminal-ok"))?;
    if emergency.is_some() {
        seed_unresolved(&state_dir, &last)?;
    } else {
        seed_shutdown(&state_dir, &last, "ioc")?;
    }
    slots.push(last);
    let opts = PairPortfolioFlattenOptions {
        state_dir,
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_rounds: 2,
        verify_delay_ms: 0,
        ..Default::default()
    };
    Ok((opts, slots))
}

#[tokio::test(start_paused = true)]
async fn flatten_prior_late_emergency_recheck_vetoes_all_22_pairs() -> Result<()> {
    late_recheck(true).await
}

#[tokio::test(start_paused = true)]
async fn flatten_prior_late_main_recheck_vetoes_all_22_pairs() -> Result<()> {
    late_recheck(false).await
}

async fn late_recheck(emergency: bool) -> Result<()> {
    for fault in ["changed", "changed-fill", "final-header", "final-timeout"] {
        for flat in [false, true] {
            let (opts, mut slots) = seeded_inventory(emergency.then_some(fault))?;
            slots[37].1.fault = fault;
            if flat {
                slots[37].1.sim.set_position(Decimal::ZERO);
                slots[37].2.sim.set_position(Decimal::ZERO);
            }
            // An earlier valid emergency must not be committed either.
            slots[15].1.fault = "terminal-ok";
            seed_unresolved(&opts.state_dir, &slots[15])?;
            let paths = [
                opts.state_dir.join("TEST15.flatten.journal.jsonl"),
                opts.state_dir.join(if emergency {
                    "NVDA.flatten.journal.jsonl"
                } else {
                    "NVDA.journal.jsonl"
                }),
            ];
            let before = [fs::read(&paths[0])?, fs::read(&paths[1])?];
            run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
                .await
                .expect_err(fault);
            for idx in [15, 37] {
                assert_eq!(
                    slots[idx].1.lookups.load(Ordering::Relaxed),
                    2,
                    "{fault} slot={idx} flat={flat}"
                );
            }
            for (path, expected) in paths.iter().zip(before) {
                assert_eq!(fs::read(path)?, expected);
            }
            for (_, p, h) in slots {
                for port in [p, h] {
                    assert_eq!(port.sim.account_queries(), 2);
                    assert_eq!(port.sim.book_queries(), 0);
                    assert!(port.sim.submitted_orders().is_empty());
                }
            }
            fs::remove_dir_all(opts.state_dir)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn flatten_prior_requires_matching_fresh_final_after_authoritative_flat() -> Result<()> {
    for fault in ["terminal-ok", "third-changed", "third-header", "attested"] {
        let dir = std::env::temp_dir().join(format!("recheck-{}", uuid::Uuid::new_v4()));
        let last = slot("NVDA", true, fault)?;
        let cid = seed_shutdown(&dir, &last, "ioc")?;
        let path = dir.join("NVDA.journal.jsonl");
        let before = std::fs::read(&path)?;
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            attestation: (fault == "attested").then(|| ([cid].into(), "TICKET-01".into())),
            verify_rounds: 2,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let result = run_portfolio_flatten_with_ports("limited", vec![last.clone()], &opts).await;
        if fault == "terminal-ok" {
            assert_eq!(result?.journals_reconciled, 1);
            aleph_exec::ExecutionJournal::check_clean_restart(&path)?;
        } else {
            result.expect_err(fault);
            assert_eq!(std::fs::read(&path)?, before);
        }
        let attested = fault == "attested";
        assert_eq!(
            last.1.lookups.load(Ordering::Relaxed),
            if attested { 0 } else { 3 },
            "{fault}"
        );
        for port in [last.1, last.2] {
            assert_eq!(
                port.sim.submitted_orders().len(),
                usize::from(!attested),
                "{fault}"
            );
        }
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_prior_final_reconciliation_must_fit_before_reductions() -> Result<()> {
    // Four preflight and four pre-reduction history pages leave room for
    // exactly two final pages. Only a renewed emergency avoids a final read.
    for (main_count, flat_emergency, allowed) in
        [(2, false, true), (2, true, false), (4, false, false)]
    {
        let (opts, mut slots) = inventory()?;
        let mut paths = vec![opts.state_dir.join("NVDA.journal.jsonl")];
        for (idx, slot) in slots[15..18].iter_mut().enumerate() {
            slot.1.fault = "terminal-ok";
            let suffix = if idx + 1 < main_count {
                seed_shutdown(&opts.state_dir, slot, "ioc")?;
                ""
            } else {
                seed_unresolved(&opts.state_dir, slot)?;
                ".flatten"
            };
            paths.push(
                opts.state_dir
                    .join(format!("{}{suffix}.journal.jsonl", slot.0.pair_id)),
            );
        }
        if flat_emergency {
            slots[17].1.sim.set_position(Decimal::ZERO);
            slots[17].2.sim.set_position(Decimal::ZERO);
        }
        let before = paths
            .iter()
            .map(fs::read)
            .collect::<std::io::Result<Vec<_>>>()?;
        let result = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts).await;
        let probes: usize = slots
            .iter()
            .map(|(_, p, _)| p.lookups.load(Ordering::Relaxed))
            .sum();
        if allowed {
            assert!(result?.all_verified_flat);
            assert_eq!(probes, 10);
            for path in paths {
                aleph_exec::ExecutionJournal::check_clean_restart(&path)?;
            }
        } else {
            let err = result.expect_err("the post-flat proof cannot fit");
            assert!(
                err.to_string()
                    .contains("insufficient budget for final Arcus")
            );
            assert_eq!(probes, 8);
            for (path, original) in paths.iter().zip(before) {
                assert_eq!(fs::read(path)?, original);
            }
            for (_, p, h) in slots {
                for port in [p, h] {
                    assert_eq!(port.sim.book_queries(), 0);
                    assert!(port.sim.submitted_orders().is_empty());
                }
            }
        }
        fs::remove_dir_all(opts.state_dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_prior_emergency_second_pass_cannot_refill_the_read_pool() -> Result<()> {
    let (opts, mut slots) = seeded_inventory(Some("terminal-ok"))?;
    // Six intents without native IDs. Their twelve history probes cannot
    // fit in the shared 750 units at 70 per page. Never dispatch probe 11.
    for slot in &mut slots[15..20] {
        slot.1.fault = "terminal-ok";
        seed_unresolved(&opts.state_dir, slot)?;
    }
    let err = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
        .await
        .expect_err("shared history budget");
    assert!(format!("{err:#}").contains("order recovery lookup failed"));
    let mut probes = 0;
    for (cfg, p, h) in slots {
        let count = p.lookups.load(Ordering::Relaxed);
        probes += count;
        if count > 0 {
            let path = opts
                .state_dir
                .join(format!("{}.flatten.journal.jsonl", cfg.pair_id));
            let old = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
            assert_eq!(old.unresolved.len(), 1);
        }
        for port in [p, h] {
            assert_eq!(port.sim.book_queries(), 0);
            assert!(port.sim.submitted_orders().is_empty());
        }
    }
    assert_eq!(probes, 10);
    fs::remove_dir_all(opts.state_dir)?;
    Ok(())
}

#[tokio::test]
async fn flatten_prior_emergency_proof_allows_exact_22_pairs_and_residual() -> Result<()> {
    let (opts, slots) = seeded_inventory(Some("prior-partial"))?;
    let residual = Decimal::new(6, 2);
    slots[37].1.sim.set_position(residual);
    let path = opts.state_dir.join("NVDA.flatten.journal.jsonl");
    let old = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
    let report = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts).await?;
    assert!(report.all_verified_flat && report.slots.len() == 38);
    assert_eq!(slots[37].1.lookups.load(Ordering::Relaxed), 2);
    let mut seen = BTreeSet::new();
    for (idx, (_, p, h)) in slots.iter().enumerate() {
        for (port, buy) in [(p, false), (h, true)] {
            let orders = port.sim.submitted_orders();
            assert_eq!(orders.len(), usize::from(idx >= 15));
            for req in orders {
                let expected = if idx == 37 && !buy {
                    residual
                } else {
                    Decimal::new(1, 1)
                };
                assert_eq!((req.is_buy, req.qty), (buy, expected));
                assert!(req.reduce_only && req.tif == OrderTimeInForce::Ioc);
                assert!(!old.unresolved.contains_key(&req.client_order_id));
                assert!(seen.insert(req.client_order_id));
            }
        }
    }
    aleph_exec::ExecutionJournal::check_clean_restart(&path)?;
    fs::remove_dir_all(opts.state_dir)?;
    Ok(())
}

fn add_prior_hl(
    dir: &std::path::Path,
    slot: &Slot,
    emergency: bool,
    reused: Option<String>,
) -> Result<PathBuf> {
    use crate::runtime::venue_port::LegRole;
    use crate::strategy::pair_basis::ids::OrderPurpose;
    use aleph_domain::JournalNs;
    use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord as Record};
    let (cfg, p, h) = slot;
    let (suffix, track, purpose) = if emergency {
        (".flatten", "pair_basis_flatten", OrderPurpose::Flatten)
    } else {
        (
            "",
            OrderIdentityScope::PORTFOLIO_TRACK,
            OrderPurpose::Shutdown,
        )
    };
    let path = dir.join(format!("{}{suffix}.journal.jsonl", cfg.pair_id));
    let ns = OrderIdentityScope::portfolio("limited").namespace(cfg);
    let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
    let cid = ns.client_id(journal.session_epoch(), LegRole::Primary, purpose, 1)?;
    journal.write_session_start(ns.session_venue([p, h]), track, &cfg.pair_id, JournalNs(1))?;
    journal.append(&Record::IntentPendingCreate {
        client_id: reused.unwrap_or(cid),
        venue: p.spec().venue.as_str().into(),
        market_id: 0,
        side: "sell".into(),
        qty: "0.1".into(),
        price: "100".into(),
        journal_ns: JournalNs(2),
        kind: Some(format!("reduce_only:ioc:synthetic:{}", p.spec().market)),
    })?;
    Ok(path)
}

#[tokio::test]
async fn flatten_prior_mixed_or_reused_intent_blocks_all_22_before_cancel() -> Result<()> {
    for emergency in [false, true] {
        for duplicate in [false, true] {
            let (opts, mut slots) = inventory()?;
            let path = opts.state_dir.join("NVDA.journal.jsonl");
            let arcus = Prior::inspect(path.clone(), false)?;
            let reuse = duplicate.then(|| arcus.scan.unresolved.keys().next().unwrap().clone());
            // A flat, HL-only slot outside the Arcus lookup loop must still
            // block the 22 intact pairs, even as the very last slot.
            slots.swap(14, 37);
            let hl = add_prior_hl(&opts.state_dir, &slots[37], emergency, reuse)?;
            let before = (fs::read(&path)?, fs::read(&hl)?);
            let err = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
                .await
                .expect_err("all unresolved intents require unique positive evidence");
            assert!(err.to_string().contains("unproven or duplicate intent"));
            assert_eq!(slots[14].1.lookups.load(Ordering::Relaxed), 1);
            assert_eq!((fs::read(&path)?, fs::read(&hl)?), before);
            for (_, p, h) in slots {
                for port in [p, h] {
                    assert_eq!(port.sim.cancel_calls(), 0);
                    assert_eq!(port.sim.account_queries(), 0);
                    assert!(port.sim.submitted_orders().is_empty());
                }
            }
            fs::remove_dir_all(opts.state_dir)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn flatten_prior_bad_last_inventory_blocks_all_22_before_quotes() -> Result<()> {
    for fault in [
        "initial-open",
        "initial-error",
        "initial-weak",
        "sub-lot",
        "future-initial",
        "changed-side",
        "changed-qty",
        "changed-flat",
        "confirmed-open",
        "confirmed-weak",
        "verify-err",
        "missing-final",
    ] {
        let (opts, mut slots) = inventory()?;
        slots[37].2.fault = fault;
        let main = opts.state_dir.join("NVDA.journal.jsonl");
        let old = fs::read(&main)?;
        run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
            .await
            .expect_err(fault);
        assert_eq!(fs::read(&main)?, old);
        assert_eq!(slots[37].1.lookups.load(Ordering::Relaxed), 1);
        for (cfg, p, h) in slots {
            for port in [p, h] {
                assert_eq!(port.sim.cancel_calls(), 1);
                assert_eq!(port.sim.book_queries(), 0, "{fault}");
                assert!(port.sim.submitted_orders().is_empty(), "{fault}");
            }
            assert!(
                !opts
                    .state_dir
                    .join(format!("{}.flatten.journal.jsonl", cfg.pair_id))
                    .exists()
            );
        }
        fs::remove_dir_all(opts.state_dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_prior_unfinished_new_ioc_blocks_later_slots_and_reconciliation() -> Result<()> {
    for outcome in [
        SimOrderOutcome::FillRatio(Decimal::new(5, 1)),
        SimOrderOutcome::UncertainTimeout,
        SimOrderOutcome::Reject("synthetic".into()),
    ] {
        let (opts, slots) = inventory()?;
        let first = &slots[15].1.sim;
        first.push_outcome(outcome);
        let main = opts.state_dir.join("NVDA.journal.jsonl");
        let old = fs::read(&main)?;
        let err = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
            .await
            .expect_err("incomplete emergency attempt");
        assert!(err.to_string().contains("prior IOC recovery halted"));
        assert_eq!(first.submitted_orders().len(), 1);
        assert!(slots[15].2.sim.submitted_orders().is_empty());
        let journal = opts.state_dir.join("TEST15.flatten.journal.jsonl");
        assert!(journal.is_file());
        assert!(aleph_exec::ExecutionJournal::check_clean_restart(&journal).is_err());
        assert_eq!(fs::read(&main)?, old);
        for (_, p, h) in &slots[16..] {
            for port in [p, h] {
                assert_eq!(port.sim.account_queries(), 2);
                assert_eq!(port.sim.book_queries(), 0);
                assert!(port.sim.submitted_orders().is_empty());
            }
        }
        fs::remove_dir_all(opts.state_dir)?;
    }
    Ok(())
}
