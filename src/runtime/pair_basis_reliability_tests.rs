//! Exercise the actual dispatch and recovery paths on in-memory venues only.

use super::*;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, adapters::SimVenuePort, live::derive_hl_cloid,
};
use crate::strategy::{kalman_basis::SessionRegime, pair_basis::PairStepOutcome};
use aleph_domain::ArcusClientOrderId;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

const T0: u64 = 1_797_200_000_000;

pub(super) struct TestState(pub(super) PathBuf);

impl TestState {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("pair-id-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).expect("private test state");
        Self(path)
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn example() -> PairPortfolioConfig {
    toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .expect("portfolio fixture")
}

pub(super) fn simulated_port(spec: &VenueMarketSpec, bid_cents: i64) -> Result<SimVenuePort> {
    let port = SimVenuePort::new(spec.clone(), 500.0)?;
    port.set_book(NormalizedLegBook::from_l1(
        T0,
        T0,
        Decimal::new(bid_cents, 2),
        Decimal::TEN,
        Decimal::new(bid_cents + 1, 2),
        Decimal::TEN,
    )?);
    Ok(port)
}

#[tokio::test]
async fn independent_slot_journals_produce_distinct_first_orders_and_cloids() -> Result<()> {
    let state = TestState::new();
    let portfolio = example();
    let slots = portfolio.expand_and_validate()?;
    assert_eq!(slots.len(), 34, "expected the 34-slot example");
    let mut first_ids = HashSet::new();
    let mut cloids = HashSet::new();
    let mut all_ids = HashSet::new();
    let mut per_venue = BTreeMap::new();
    // Drive each slot independently at the same epoch, without lifting the portfolio risk cap.
    for (mut cfg, audit) in slots {
        let path = state.0.join(format!("{}.journal.jsonl", cfg.pair_id));
        let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
        assert_eq!(journal.session_epoch(), 1);
        journal.write_session_start(
            format!("{}_{}", cfg.primary.venue, cfg.hedge.venue),
            "track02_pair_basis_portfolio",
            &cfg.pair_id,
            JournalNs(T0 * 1_000_000),
        )?;
        let primary = simulated_port(&cfg.primary, 9_999)?;
        let hedge = simulated_port(&cfg.hedge, 10_025)?;
        let now = T0 + cfg.persist_ms;
        cfg.dry_run = false;
        let mut coord = PairBasisCoordinator::new_for_portfolio(
            cfg,
            primary.clone(),
            hedge.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            Some(journal),
            OrderIdentityScope::portfolio(&portfolio.portfolio_id),
        )?;
        let fx = |ts| {
            audit
                .requires_cross_stablecoin_peg
                .then(|| FxQuote::new(1.0, 1.0, ts))
        };
        assert_eq!(now - T0, 250);
        for (at, expected) in [(T0, "persistence_arming"), (now - 1, "persistence_waiting")] {
            let tick = coord.step_virtual(at, fx(at), SessionRegime::UsRth).await?;
            assert!(
                matches!(&tick, PairStepOutcome::Hold { reason } if reason == expected),
                "expected {expected}, got {tick:?}"
            );
            assert!(primary.submitted_orders().is_empty() && hedge.submitted_orders().is_empty());
        }
        let outcome = coord
            .step_virtual(now, fx(now), SessionRegime::UsRth)
            .await?;
        assert!(
            matches!(outcome, PairStepOutcome::PairedExecuted {
                kind: "enter", first_leg: LegRole::Hedge, first_filled, second_filled, ..
            } if first_filled > Decimal::ZERO && first_filled == second_filled),
            "expected a hedge-first entry, got {outcome:?}"
        );
        coord.flatten_for_shutdown(now + 100).await?;
        coord.verify_clean_shutdown(now + 200).await?;
        drop(coord);
        assert_eq!(
            ExecutionJournal::check_clean_restart(&path)?.last_completed_epoch,
            Some(1)
        );
        for port in [&primary, &hedge] {
            let orders = port.submitted_orders();
            assert_eq!(orders.len(), 2);
            assert!(!orders[0].reduce_only && orders[1].reduce_only);
            assert_eq!(port.position(), Decimal::ZERO);
            for order in orders {
                if port.spec().venue == VenueKind::Arcus {
                    ArcusClientOrderId::validate_venue_ascii(&order.client_order_id)?;
                }
                all_ids.insert(order.client_order_id);
            }
        }
        let first = &hedge.submitted_orders()[0].client_order_id;
        first_ids.insert(first.clone());
        cloids.insert(derive_hl_cloid(first));
        *per_venue.entry(hedge.spec().venue.as_str()).or_insert(0) += 1;
    }
    assert_eq!(
        (first_ids.len(), cloids.len(), all_ids.len()),
        (34, 34, 136),
        "distinct first IDs, HL cloids and total IDs including shutdown, first orders by venue {per_venue:?}"
    );
    Ok(())
}

async fn check_manual_flatten(
    portfolio_id: &str,
    configs: Vec<PairBasisConfig>,
    expected_arcus: usize,
) -> Result<()> {
    let state = TestState::new();
    let mut slots = Vec::new();
    for cfg in configs {
        let primary = simulated_port(&cfg.primary, 9_999)?;
        let hedge = simulated_port(&cfg.hedge, 10_025)?;
        primary.set_position(Decimal::new(2, 1));
        hedge.set_position(Decimal::new(-2, 1));
        slots.push((cfg, primary, hedge));
    }
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        verify_delay_ms: 0,
        ..Default::default()
    };
    let report = run_portfolio_flatten_with_ports(portfolio_id, slots.clone(), &opts).await?;
    assert!(report.all_verified_flat);
    assert_eq!(report.pair_count, slots.len());
    // The simulator accepts arbitrary strings. Validate the requests it actually received.
    let mut unique = HashSet::new();
    let mut lengths = BTreeMap::new();
    let mut invalid = 0;
    let mut arcus_count = 0;
    for (_, primary, hedge) in slots {
        for (port, buy) in [(primary, false), (hedge, true)] {
            let orders = port.submitted_orders();
            assert_eq!(orders.len(), 1);
            let request = &orders[0];
            assert!(unique.insert(request.client_order_id.clone()));
            assert_eq!(request.client_order_id.len(), 35);
            assert_eq!(port.cancel_calls(), 1);
            assert!(request.reduce_only);
            assert_eq!(request.tif, OrderTimeInForce::Ioc);
            assert_eq!(request.is_buy, buy);
            assert_eq!(port.position(), Decimal::ZERO);
            if port.spec().venue == VenueKind::Arcus {
                arcus_count += 1;
                *lengths.entry(request.client_order_id.len()).or_insert(0) += 1;
                if ArcusClientOrderId::validate_venue_ascii(&request.client_order_id).is_err() {
                    invalid += 1;
                }
            }
        }
    }
    assert_eq!(arcus_count, expected_arcus);
    assert_eq!(
        invalid, 0,
        "invalid Arcus IDs out of {arcus_count}, byte lengths {lengths:?}"
    );
    Ok(())
}

#[tokio::test]
async fn substep_residual_blocks_startup_and_reconciliation() -> Result<()> {
    let state = TestState::new();
    let mut cfg = base_cfg();
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    // The strategy lot increased since the last session. The venue still reports 0.04.
    for leg in [&mut cfg.primary, &mut cfg.hedge] {
        leg.step_size = Decimal::new(1, 1);
        leg.min_order_size = leg.step_size;
    }
    cfg.validate()?;
    p.set_position(Decimal::new(4, 2));
    let path = state.0.join("base.journal.jsonl");
    let ns = OrderIdentityScope::portfolio("audit").namespace(&cfg);
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        ns.session_venue([&p, &h]),
        "track02_pair_basis_portfolio",
        &cfg.pair_id,
        JournalNs(1),
    )?;
    drop(j);
    let before = std::fs::read(&path)?;
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_delay_ms: 0,
        ..Default::default()
    };
    let startup = startup::flat_accounts(&cfg, &p, &h, Instant::now()).await;
    let slots = vec![(cfg, p.clone(), h)];
    let flatten = run_portfolio_flatten_with_ports("audit", slots, &opts).await;
    assert!(
        startup.is_err() && flatten.is_err(),
        "startup={startup:?} flatten={flatten:?}"
    );
    assert!(
        flatten
            .unwrap_err()
            .to_string()
            .contains("below reduction step")
    );
    assert_eq!(std::fs::read(&path)?, before);
    assert!(p.submitted_orders().is_empty());
    assert!(!state.0.join("base.flatten.journal.jsonl").exists());
    Ok(())
}

#[tokio::test]
async fn substep_remainder_after_reduction_prevents_clean_shutdown() -> Result<()> {
    let state = TestState::new();
    let cfg = base_cfg();
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    h.set_position(Decimal::new(-104, 3));
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_delay_ms: 0,
        ..Default::default()
    };
    let slots = vec![(cfg, p, h.clone())];
    let failure = run_portfolio_flatten_with_ports("audit", slots, &opts)
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("below reduction step"));
    assert_eq!(h.position(), Decimal::new(-4, 3));
    assert_eq!(h.submitted_orders().len(), 1);
    assert!(recovery::check_directory(&state.0, &[]).is_err());
    Ok(())
}

#[tokio::test]
async fn manual_flatten_submits_venue_valid_arcus_ids_across_portfolio() -> Result<()> {
    let portfolio = example();
    let configs = portfolio
        .expand_and_validate()?
        .into_iter()
        .map(|(cfg, _)| cfg)
        .collect();
    check_manual_flatten(&portfolio.portfolio_id, configs, 23).await
}

#[tokio::test]
async fn manual_flatten_accepts_arcus_on_hedge_leg_with_long_names() -> Result<()> {
    let portfolio = example();
    let (mut cfg, _) = portfolio
        .expand_and_validate()?
        .into_iter()
        .find(|(c, _)| c.primary.venue == VenueKind::Arcus)
        .expect("Arcus example");
    std::mem::swap(&mut cfg.primary, &mut cfg.hedge);
    cfg.pair_id = "long_pair_".repeat(6);
    cfg.primary.market = "xyz:SYNTHETIC_LONG_MARKET".into();
    cfg.hedge.market = "SYNTHETIC_LONG_MARKET-USD".into();
    cfg.validate()?;
    check_manual_flatten(&portfolio.portfolio_id, vec![cfg], 1).await
}

#[tokio::test]
async fn portfolio_flatten_once_recovers_dirty_journal_and_fails_closed_when_residual_remains() {
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};

    let mut cfg = base_cfg();
    cfg.pair_id = "recover_nvda".to_owned();
    let state_dir = std::env::temp_dir().join(format!(
        "alephtx_pb_flatten_once_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let run_opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 5_000,
        max_duration_secs: Some(5),
        ..PairBasisRunOptions::default()
    };

    // 1. Trigger a dirty shutdown via UncertainTimeout on leg 1 so journal blocks restart.
    let p_sim = SimVenuePort::new(cfg.primary.clone(), 100.0).unwrap();
    let h_sim = SimVenuePort::new(cfg.hedge.clone(), 100.0).unwrap();
    let now = SystemClock.now_unix_ms();
    p_sim.set_book(
        NormalizedLegBook::from_l1(
            now,
            now,
            Decimal::new(9999, 2),
            Decimal::TEN,
            Decimal::new(10000, 2),
            Decimal::TEN,
        )
        .unwrap(),
    );
    h_sim.set_book(
        NormalizedLegBook::from_l1(
            now,
            now,
            Decimal::new(10020, 2),
            Decimal::TEN,
            Decimal::new(10021, 2),
            Decimal::TEN,
        )
        .unwrap(),
    );
    p_sim.push_outcome(SimOrderOutcome::UncertainTimeout);
    let dirty_err = run_guarded_portfolio_loop(
        "test_flatten_once",
        40.0,
        vec![(cfg.clone(), p_sim.clone(), h_sim.clone())],
        &run_opts,
        ShutdownLatch::new(),
        |_, _, _| None,
    )
    .await
    .expect_err("uncertain halt must leave dirty shutdown");
    assert!(dirty_err.to_string().contains("shutdown unverified"));

    // 2. Flatten without --confirm-live-canary MUST refuse fail-closed.
    let no_confirm = PairPortfolioFlattenOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: false,
        reconcile_journal: true,
        verify_rounds: 2,
        verify_delay_ms: 1,
        ..Default::default()
    };
    assert!(
        run_portfolio_flatten_with_ports(
            "test_flatten_once",
            vec![(cfg.clone(), p_sim.clone(), h_sim.clone())],
            &no_confirm,
        )
        .await
        .is_err()
    );

    // 3. Seed an open position + reject flatten -> MUST fail incomplete and keep journal blocked!
    p_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let _ = p_sim
        .submit_order(&VenueOrderReq {
            client_order_id: "seed-open".to_owned(),
            is_buy: true,
            qty: Decimal::new(2, 1),
            limit_price: Decimal::new(10010, 2),
            tif: crate::runtime::venue_port::OrderTimeInForce::Ioc,
            reduce_only: false,
        })
        .await
        .unwrap();
    p_sim.push_outcome(SimOrderOutcome::Reject("exchange_halted".to_owned()));
    let flat_opts = PairPortfolioFlattenOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_rounds: 2,
        verify_delay_ms: 1,
        ..Default::default()
    };
    let inc_err = run_portfolio_flatten_with_ports(
        "test_flatten_once",
        vec![(cfg.clone(), p_sim.clone(), h_sim.clone())],
        &flat_opts,
    )
    .await
    .expect_err("rejected flatten leaving open position must fail incomplete");
    assert!(inc_err.to_string().contains("flatten incomplete"));

    // A flat account cannot resolve the original timeout, even after a successful IOC.
    let path = state_dir.join("recover_nvda.journal.jsonl");
    let original = std::fs::read(&path).unwrap();
    p_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let result = run_portfolio_flatten_with_ports(
        "test_flatten_once",
        vec![(cfg.clone(), p_sim.clone(), h_sim.clone())],
        &flat_opts,
    )
    .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("unresolved intent")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(ExecutionJournal::check_clean_restart(&path).is_err());
    assert_eq!(p_sim.position(), Decimal::ZERO);
    let orders = p_sim.submitted_orders();
    let cid = orders.first().unwrap().client_order_id.clone();
    p_sim.set_recovery_lookup(crate::runtime::venue_port::RecoveryLookup::Terminal(
        VenueOrderResult {
            client_order_id: cid,
            exchange_order_id: Some("sim-confirmed".into()),
            status: VenueOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: None,
        },
    ));
    let flat_rep = run_portfolio_flatten_with_ports(
        "test_flatten_once",
        vec![(cfg.clone(), p_sim.clone(), h_sim.clone())],
        &flat_opts,
    )
    .await
    .unwrap();
    assert_eq!(flat_rep.status, "VERIFIED_FLAT");
    assert!(flat_rep.all_verified_flat);
    assert_eq!(p_sim.submitted_orders().len(), orders.len());
    assert_ne!(
        orders[orders.len() - 1].client_order_id,
        orders[orders.len() - 2].client_order_id
    );
    assert_eq!(flat_rep.journals_reconciled, 1);
    assert!(flat_rep.slots[0].journal_reconciled);

    let latch_ok = ShutdownLatch::new();
    latch_ok.trigger();
    let restart_rep = run_guarded_portfolio_loop(
        "test_flatten_once",
        40.0,
        vec![(cfg, p_sim, h_sim)],
        &run_opts,
        latch_ok,
        |_, _, _| None,
    )
    .await
    .unwrap();
    assert_eq!(restart_rep.stop_reason, "startup_cancelled_shutdown");
    assert!(!restart_rep.session_started);
    assert!(!restart_rep.all_clean_shutdown_verified);
    assert!(!restart_rep.full_portfolio_flat_verified);
    assert_eq!(restart_rep.expected_pair_count, 1);
    assert_eq!(restart_rep.pair_count, 0);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn flat_new_account_cannot_close_an_unbound_session_without_pending_orders() -> Result<()> {
    let state = TestState::new();
    let cfg = base_cfg();
    let path = state.0.join("base.journal.jsonl");
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        "old",
        "track02_pair_basis_portfolio",
        &cfg.pair_id,
        JournalNs(1),
    )?;
    drop(j);
    let before = std::fs::read(&path)?;
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        ..Default::default()
    };
    let err = run_portfolio_flatten_with_ports("audit", vec![(cfg, p.clone(), h.clone())], &opts)
        .await
        .unwrap_err();
    assert_eq!(p.cancel_calls() + h.cancel_calls(), 0);
    assert_eq!(p.account_queries() + h.account_queries(), 0);
    assert!(err.to_string().contains("legacy"));
    assert_eq!(std::fs::read(&path)?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn recovery_rejects_symlinks_even_for_unconfigured_sidecars() -> Result<()> {
    for suffix in ["", ".epoch", ".epoch.tmp"] {
        let state = TestState::new();
        let path = state
            .0
            .join(format!("orphan.flatten.journal.jsonl{suffix}"));
        std::os::unix::fs::symlink(state.0.join("missing"), path)?;
        assert!(recovery::check_directory(&state.0, &[]).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn recovery_checks_both_accounts_before_cancel_even_with_no_unresolved_id() -> Result<()> {
    let state = TestState::new();
    let cfg = base_cfg();
    let path = state.0.join("base.journal.jsonl");
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    let ns = OrderIdentityScope::portfolio("audit").namespace(&cfg);
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        ns.session_venue([&p, &h]),
        "track02_pair_basis_portfolio",
        &cfg.pair_id,
        JournalNs(1),
    )?;
    drop(j);
    let before = std::fs::read(&path)?;
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        ..Default::default()
    };
    let slots = vec![(cfg, p.clone(), h.clone())];
    for changed in [&p, &h] {
        changed.set_account_scope("another");
        assert!(
            run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
                .await
                .is_err()
        );
        assert_eq!(p.cancel_calls() + h.cancel_calls(), 0);
        assert_eq!(std::fs::read(&path)?, before);
        changed.set_account_scope("synthetic");
    }
    let report = run_portfolio_flatten_with_ports("audit", slots, &opts).await?;
    assert_eq!(report.journals_reconciled, 1);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn attestation_needs_unique_targets_no_oid_and_two_authoritative_rounds() -> Result<()> {
    use crate::runtime::venue_port::{RecoveryLookup, adapters::SimOrderOutcome};
    use crate::strategy::pair_basis::dispatch::submit_journaled;

    let state = TestState::new();
    let mut cfg = base_cfg();
    cfg.hedge.venue = VenueKind::Bulk;
    cfg.hedge.market = "SYNTHETIC-USD".into();
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    let slots = vec![(cfg.clone(), p.clone(), h.clone())];
    let path = state.0.join("base.flatten.journal.jsonl");
    let scope = OrderIdentityScope::portfolio("audit");
    let a = recovery::Attempt::prepare(path.clone(), "base", scope.namespace(&cfg), [&p, &h])?;
    assert!(!path.exists());
    let cid = a.ids[0].clone();
    let req = VenueOrderReq {
        client_order_id: cid.clone(),
        is_buy: true,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    p.push_outcome(SimOrderOutcome::UncertainTimeout);
    submit_journaled(&p, &req, SystemClock.now_unix_ms() - 61_000, |r| {
        a.append(r)
    })
    .await?;
    let second = a.ids[1].clone();
    h.push_outcome(SimOrderOutcome::UncertainTimeout);
    let other = VenueOrderReq {
        client_order_id: second.clone(),
        ..req
    };
    submit_journaled(&h, &other, SystemClock.now_unix_ms() - 61_000, |r| {
        a.append(r)
    })
    .await?;
    h.set_recovery_lookup(RecoveryLookup::Unsupported);
    assert!(a.finish(true).is_err());
    drop(a);
    assert!(recovery::check_directory(&state.0, &[]).is_err());
    let before = std::fs::read(&path)?;
    let mut opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_rounds: 2,
        verify_delay_ms: 1,
        ..Default::default()
    };
    p.set_recovery_lookup(RecoveryLookup::NotFound);
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    let calls = p.cancel_calls();
    opts.attestation = Some((["wrong".to_owned()].into(), "TICKET-01".to_owned()));
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    assert_eq!(p.cancel_calls(), calls);
    opts.attestation = Some(([cid.clone()].into(), "TICKET-01".into()));
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path)?, before);
    opts.attestation = Some(([cid, second].into(), "TICKET-01".into()));
    opts.verify_rounds = 1;
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    opts.verify_rounds = 2;
    for lookup in [RecoveryLookup::Inconclusive, RecoveryLookup::Unsupported] {
        p.set_recovery_lookup(lookup);
        assert!(
            run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
                .await
                .is_err()
        );
    }
    p.set_recovery_lookup(RecoveryLookup::NotFound);
    p.set_authoritative_account(false);
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    p.set_authoritative_account(true);
    p.set_position(Decimal::new(4, 3));
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await
            .is_err()
    );
    p.set_position(Decimal::ZERO);
    assert_eq!(std::fs::read(&path)?, before);
    let cancels = p.cancel_calls();
    let reads = p.account_queries();
    p.set_open_orders(1);
    let recovery = run_portfolio_flatten_with_ports("audit", slots.clone(), &opts);
    tokio::pin!(recovery);
    let started = tokio::time::Instant::now();
    assert!(futures::poll!(&mut recovery).is_pending());
    assert_eq!(
        p.cancel_calls() - cancels,
        1,
        "attestation waited before cancelling"
    );
    tokio::time::advance(std::time::Duration::from_millis(59_999)).await;
    assert!(futures::poll!(&mut recovery).is_pending());
    assert_eq!(std::fs::read(&path)?, before);
    let report = recovery.await?;
    assert!(started.elapsed() >= std::time::Duration::from_secs(60));
    assert_eq!(report.manual_attestations, 2);
    assert_eq!(p.cancel_calls() - cancels, 1);
    assert_eq!(p.account_queries() - reads, 3);
    assert_eq!(p.submitted_orders().len(), 1);
    let audit = std::fs::read_to_string(&path)?;
    assert!(audit.contains("operator_unwitnessed_ioc_v1") && audit.contains("TICKET-01"));
    assert!(audit.contains("Unsupported") && audit.contains("NotFound"));
    assert!(!audit.contains("intent_terminal"));
    recovery::check_directory(&state.0, &[])?;
    assert!(
        run_portfolio_flatten_with_ports("audit", slots, &opts)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path)?, audit);
    Ok(())
}

#[tokio::test]
async fn prepare_only_and_failed_wal_never_send_or_allocate_a_recovery_epoch() -> Result<()> {
    use crate::strategy::pair_basis::dispatch::submit_journaled;
    let state = TestState::new();
    let cfg = base_cfg();
    let p = simulated_port(&cfg.primary, 9_999)?;
    let h = simulated_port(&cfg.hedge, 10_025)?;
    let slots = vec![(cfg, p.clone(), h)];
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        ..Default::default()
    };
    assert!(
        run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
            .await?
            .all_verified_flat
    );
    assert_eq!(
        std::fs::read_dir(&state.0)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<HashSet<_>>>()?,
        HashSet::from([state.0.join("audit.lock"), state.0.join("base.lock")]),
        "only the route and pair locks, no journal or epoch"
    );
    let req = VenueOrderReq {
        client_order_id: "synthetic".into(),
        is_buy: true,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    assert!(
        submit_journaled(&p, &req, T0, |_| anyhow::bail!("synthetic WAL failure"))
            .await
            .is_err()
    );
    assert!(p.submitted_orders().is_empty());

    for suffix in ["journal.jsonl", "flatten.journal.jsonl"] {
        let path = state.0.join(format!("removed_pair.{suffix}"));
        std::fs::write(&path, b"{")?;
        let prev = p.cancel_calls();
        assert!(
            run_portfolio_flatten_with_ports("audit", slots.clone(), &opts)
                .await
                .is_err()
        );
        assert_eq!(p.cancel_calls(), prev);
        assert_eq!(std::fs::read(&path)?, b"{");
        std::fs::remove_file(path)?;
    }
    Ok(())
}
