use super::*;
use crate::runtime::pair_basis_runner::{
    PairBasisSessionReport, run_canary_preflight, run_guarded_pair_loop,
};
use crate::runtime::venue_port::adapters::SimVenuePort;
use std::path::PathBuf;

struct Fixture {
    opts: PairBasisRunOptions,
    slots: Vec<(PairBasisConfig, SimVenuePort, SimVenuePort)>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let portfolio: PairPortfolioConfig = toml::from_str(include_str!(
            "../../config.pair_basis.multivenue_portfolio.example.toml"
        ))?;
        let mut slots = Vec::new();
        for (cfg, _) in portfolio.expand_and_validate()?.into_iter().take(18) {
            let p = SimVenuePort::new(cfg.primary.clone(), 100.0)?;
            let h = SimVenuePort::new(cfg.hedge.clone(), 100.0)?;
            slots.push((cfg, p, h));
        }
        assert_eq!(slots.len(), 18);
        let opts = PairBasisRunOptions {
            state_dir: std::env::temp_dir().join(format!("pb-start-{}", uuid::Uuid::new_v4())),
            confirm_live_canary: true,
            max_duration_secs: Some(0),
            ..Default::default()
        };
        std::fs::create_dir(&opts.state_dir)?;
        Ok(Self { opts, slots })
    }

    fn path(&self, index: usize) -> PathBuf {
        self.opts
            .state_dir
            .join(format!("{}.journal.jsonl", self.slots[index].0.pair_id))
    }

    fn coords(&self) -> Result<Vec<PairBasisCoordinator<SimVenuePort, SimVenuePort>>> {
        self.slots
            .iter()
            .enumerate()
            .map(|(index, (cfg, p, h))| {
                PairBasisCoordinator::new_for_portfolio(
                    cfg.clone(),
                    p.clone(),
                    h.clone(),
                    200.0,
                    utc_day_from_ms(SystemClock.now_unix_ms()),
                    Some(ExecutionJournal::open_and_check_restart(&self.path(index))?),
                    OrderIdentityScope::portfolio("startup"),
                )
            })
            .collect()
    }

    fn assert_no_dispatch(&self) {
        for (_, p, h) in &self.slots {
            for port in [p, h] {
                assert!(port.submitted_orders().is_empty());
                assert_eq!(port.cancel_calls(), 0);
            }
        }
    }

    async fn run(&self, stop: ShutdownLatch) -> Result<PortfolioLiveSessionReport> {
        run_guarded_portfolio_loop(
            "startup",
            100.0,
            self.slots.clone(),
            &self.opts,
            stop,
            |_, _, _| None,
        )
        .await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.opts.state_dir);
    }
}

impl Fixture {
    fn clean_session(
        &self,
        i: usize,
        scope: OrderIdentityScope<'_>,
        emergency: bool,
    ) -> Result<PathBuf> {
        let (cfg, p, h) = &self.slots[i];
        let path = if emergency {
            self.opts
                .state_dir
                .join(format!("{}.flatten.journal.jsonl", cfg.pair_id))
        } else {
            self.path(i)
        };
        let mut j = ExecutionJournal::open_and_check_restart(&path)?;
        j.write_session_start(
            scope.namespace(cfg).session_venue([p, h]),
            if emergency {
                "pair_basis_flatten"
            } else {
                scope.main_track()
            },
            &cfg.pair_id,
            JournalNs(1),
        )?;
        j.write_clean_shutdown(JournalNs(2))?;
        Ok(path)
    }

    async fn run_single(&self) -> Result<PairBasisSessionReport> {
        let (cfg, p, h) = self.slots[0].clone();
        run_guarded_pair_loop(cfg, p, h, &self.opts, ShutdownLatch::new(), |_| None).await
    }
}

#[tokio::test]
async fn preflights_check_local_history_before_reading_credentials() -> Result<()> {
    let f = Fixture::new()?;
    let portfolio: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))?;
    let cfg = &f.slots[0].0;
    let root = &f.opts.state_dir;
    // A nonexistent env file makes contact with any venue impossible.
    let env = [root.join("missing.env").to_string_lossy().into_owned()];
    let errors = async |dir: Option<&std::path::Path>| {
        [
            run_canary_preflight(cfg.clone(), &env, dir)
                .await
                .unwrap_err(),
            run_portfolio_preflight(&portfolio, &env, dir)
                .await
                .unwrap_err(),
        ]
    };
    let path = f.path(0);
    let epoch = aleph_exec::journal::epoch_sidecar_path(&path);
    for contents in ["broken", "65535"] {
        std::fs::write(&epoch, contents)?;
        for err in errors(Some(root)).await {
            assert!(err.to_string().contains("epoch"), "{err}");
        }
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&epoch)?, contents);
    }
    std::fs::write(&epoch, "1")?;
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        "wrong",
        OrderIdentityScope::SINGLE_TRACK,
        &cfg.pair_id,
        JournalNs(1),
    )?;
    j.write_clean_shutdown(JournalNs(2))?;
    drop(j);
    let before = std::fs::read(&path)?;
    let [single, multi] = errors(Some(root)).await;
    assert!(single.to_string().contains("legacy"));
    assert!(multi.to_string().contains("another pair or route"));
    for err in errors(None).await {
        assert!(err.to_string().contains("reading env file"));
    }
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(
        ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
        3
    );
    Ok(())
}

#[tokio::test]
async fn overlapping_pair_lock_blocks_another_portfolio_before_startup_or_cancel() -> Result<()> {
    let f = Fixture::new()?;
    let pair = &f.slots[17].0.pair_id;
    let _other = ProcessLockGuard::acquire(f.opts.state_dir.join(format!("{pair}.lock")))?;
    let opts = PairPortfolioFlattenOptions {
        state_dir: f.opts.state_dir.clone(),
        confirm_live_canary: true,
        verify_delay_ms: 0,
        ..Default::default()
    };
    for error in [
        f.run(ShutdownLatch::new()).await.unwrap_err(),
        run_portfolio_flatten_with_ports("other", f.slots.clone(), &opts)
            .await
            .unwrap_err(),
    ] {
        assert!(error.to_string().contains("already held"));
    }
    f.assert_no_dispatch();
    assert!(!f.path(0).exists());
    assert_eq!(f.slots[0].1.account_queries(), 0);
    Ok(())
}

#[test]
fn preflight_matches_both_bound_journals_to_the_ordered_markets_and_route() -> Result<()> {
    let f = Fixture::new()?;
    let (cfg, p, h) = &f.slots[0];
    let scope = OrderIdentityScope::portfolio("startup");
    let other = OrderIdentityScope::portfolio("other");
    f.clean_session(0, scope, false)?;
    f.clean_session(0, scope, true)?;
    let read = || read_history(&f.opts.state_dir, scope, std::iter::once(cfg), false);
    let history = read()?;
    let expected = scope.namespace(cfg).session_venue([p, h]);
    history.check_venue(cfg, &expected)?;
    let mut renamed = cfg.clone();
    renamed.hedge.market.push_str("-changed");
    for changed in [scope.namespace(&renamed), other.namespace(cfg)] {
        assert!(
            history
                .check_venue(cfg, &changed.session_venue([p, h]))
                .is_err()
        );
    }
    // Two clean journals with different bindings cannot both describe this slot.
    f.clean_session(0, other, true)?;
    assert!(read().is_err());
    f.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn clean_scope_mismatch_at_last_slot_prevents_every_cancellation() -> Result<()> {
    for emergency in [false, true] {
        let f = Fixture::new()?;
        let scope = OrderIdentityScope::portfolio("startup");
        let path = f.clean_session(17, scope, emergency)?;
        let before = std::fs::read(&path)?;
        f.slots[17]
            .1
            .set_account_scope("different-effective-account");
        let opts = PairPortfolioFlattenOptions {
            state_dir: f.opts.state_dir.clone(),
            confirm_live_canary: true,
            verify_delay_ms: 0,
            ..Default::default()
        };
        assert!(
            run_portfolio_flatten_with_ports("startup", f.slots.clone(), &opts)
                .await
                .is_err()
        );
        f.assert_no_dispatch();
        assert_eq!(f.slots[0].1.account_queries(), 0);
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(
            ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
            2
        );
    }
    Ok(())
}

#[tokio::test]
async fn clean_scope_mismatch_blocks_portfolio_and_single_before_epoch_allocation() -> Result<()> {
    for single in [false, true] {
        for emergency in [false, true] {
            let f = Fixture::new()?;
            let scope = if single {
                OrderIdentityScope::single()
            } else {
                OrderIdentityScope::portfolio("startup")
            };
            let path = f.clean_session(0, scope, emergency)?;
            let before = std::fs::read(&path)?;
            f.slots[0].2.set_account_scope("different-hedge");
            if single {
                assert!(f.run_single().await.is_err());
            } else {
                assert!(f.run(ShutdownLatch::new()).await.is_err());
            }
            f.assert_no_dispatch();
            assert_eq!(f.slots[0].1.account_queries(), 0);
            assert_eq!(std::fs::read(&path)?, before);
            assert_eq!(
                ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
                2
            );
            assert!(!f.path(1).exists());
        }
    }
    Ok(())
}

#[tokio::test]
async fn single_legacy_requires_original_venues_and_final_clean_shutdown() -> Result<()> {
    for (matching, clean) in [(false, true), (true, false), (true, true)] {
        let f = Fixture::new()?;
        let path = f.path(0);
        let cfg = &f.slots[0].0;
        let mut j = ExecutionJournal::open_and_check_restart(&path)?;
        j.write_session_start(
            if matching {
                format!("{}_{}", cfg.primary.venue, cfg.hedge.venue)
            } else {
                "other".into()
            },
            OrderIdentityScope::SINGLE_TRACK,
            &cfg.pair_id,
            JournalNs(1),
        )?;
        if clean {
            j.write_clean_shutdown(JournalNs(2))?;
        }
        drop(j);
        if !clean {
            ExecutionJournal::record_reconciled_recovery(
                &path,
                &aleph_exec::journal::ReconciledRecovery {
                    recovered_epoch: 1,
                    resolved_client_ids: vec![],
                    venues: vec!["synthetic".into()],
                    evidence: "synthetic".into(),
                },
                JournalNs(2),
            )?;
        }
        let before = std::fs::read(&path)?;
        if matching && clean {
            assert_eq!(f.run_single().await?.session_epoch, 2);
        } else {
            assert!(f.run_single().await.is_err());
            f.assert_no_dispatch();
            assert_eq!(std::fs::read(&path)?, before);
            assert_eq!(
                ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
                2
            );
        }
    }
    Ok(())
}

#[test]
fn legacy_cutover_requires_the_original_complete_clean_portfolio() -> Result<()> {
    let state = Fixture::new()?;
    let root = &state.opts.state_dir;
    let slots = &state.slots;
    let scope = OrderIdentityScope::portfolio("startup");
    let verify =
        || read_history(root, scope, slots.iter().map(|s| &s.0), true).map(|h| h.legacy_slots);
    assert!(verify().is_err(), "empty state is not cutover evidence");
    for (i, (cfg, _, _)) in slots.iter().enumerate() {
        let path = state.path(i);
        let mut j = ExecutionJournal::open_and_check_restart(&path)?;
        j.write_session_start(
            format!(
                "{}_{}",
                cfg.primary.venue.as_str(),
                cfg.hedge.venue.as_str()
            ),
            "track02_pair_basis_portfolio",
            &cfg.pair_id,
            JournalNs(1),
        )?;
        let before = std::fs::read(&path)?;
        assert!(verify().is_err());
        assert_eq!(std::fs::read(&path)?, before);
        j.write_clean_shutdown(JournalNs(2))?;
        drop(j);
        if i + 1 != slots.len() {
            assert!(verify().is_err());
            assert!(read_history(root, scope, slots.iter().map(|s| &s.0), false).is_err());
        }
    }
    assert_eq!(verify()?, slots.len());
    for require_legacy in [true, false] {
        assert!(
            read_history(
                root,
                scope,
                slots.iter().skip(1).map(|s| &s.0),
                require_legacy
            )
            .is_err(),
            "removing an original slot cannot shrink the cutover evidence set"
        );
    }
    let mut j = ExecutionJournal::open_and_check_restart(&state.path(0))?;
    j.write_session_start(
        "old",
        "track02_pair_basis_portfolio",
        "renamed",
        JournalNs(3),
    )?;
    j.write_clean_shutdown(JournalNs(4))?;
    drop(j);
    assert!(
        verify().is_err(),
        "a clean file for another pair cannot count"
    );
    state.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn slot_seventeen_preflight_or_portfolio_loss_failure_allocates_no_epoch() -> Result<()> {
    let f = Fixture::new()?;
    f.slots[16].1.set_authoritative_account(false);
    let err = f.run(ShutdownLatch::new()).await.unwrap_err();
    assert!(err.to_string().contains("non-authoritative"));
    assert_eq!(f.slots[17].1.account_queries(), 0);
    f.slots[16].1.set_authoritative_account(true);
    DailyLossGuard::open(
        Some(f.opts.state_dir.join("portfolio__startup.daily_loss.json")),
        0.05,
        10_000.0,
        utc_day_from_ms(SystemClock.now_unix_ms()),
    )?;
    let err = f.run(ShutdownLatch::new()).await.unwrap_err();
    assert!(err.to_string().contains("daily loss"));
    assert_eq!(f.slots[17].1.account_queries(), 1);
    for index in 0..f.slots.len() {
        assert!(!f.path(index).exists());
        assert!(!aleph_exec::journal::epoch_sidecar_path(&f.path(index)).exists());
    }
    f.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn stopped_before_session_is_read_only_on_venues_and_creates_no_session() -> Result<()> {
    let f = Fixture::new()?;
    let stop = ShutdownLatch::new();
    stop.trigger();
    let report = f.run(stop).await?;
    assert_eq!(report.stop_reason, "startup_cancelled_shutdown");
    assert!(!report.session_started);
    assert!(!report.all_clean_shutdown_verified);
    assert!(!report.full_portfolio_flat_verified);
    assert_eq!(report.expected_pair_count, 18);
    assert_eq!(report.pair_count, 0);
    for index in 0..f.slots.len() {
        assert!(!f.path(index).exists());
    }
    f.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn failure_after_first_seventeenth_or_last_start_closes_only_synced_prefix() -> Result<()> {
    for failed in [0, 16, 17] {
        let f = Fixture::new()?;
        let mut coords = f.coords()?;
        let err = commit_sessions(
            &mut coords,
            &ShutdownLatch::new(),
            &ShutdownLatch::new(),
            |index, journal, record| {
                journal.append(record)?;
                // The failed slot's write may have made it to disk. Its outcome is unknown.
                ensure!(
                    index != failed,
                    "injected SessionStart acknowledgment failure"
                );
                Ok(())
            },
        )
        .await
        .unwrap_err();
        drop(coords);
        assert!(err.to_string().contains("startup_aborted_before_dispatch"));
        for (index, (_, p, h)) in f.slots.iter().enumerate() {
            let path = f.path(index);
            if index == failed {
                assert!(ExecutionJournal::check_clean_restart(&path).is_err());
                assert_eq!(
                    crate::runtime::RecoveryJournal::inspect_recovery(&path)?.open_epoch,
                    Some(1)
                );
            } else {
                let summary = ExecutionJournal::check_clean_restart(&path)?;
                assert_eq!(summary.total_records, if index < failed { 2 } else { 0 });
            }
            assert_eq!(p.account_queries(), usize::from(index < failed));
            assert_eq!(h.account_queries(), usize::from(index < failed));
        }
        f.assert_no_dispatch();
    }
    Ok(())
}

#[tokio::test]
async fn cleanup_failure_pending_and_changed_account_each_keep_their_slot_blocked() -> Result<()> {
    let f = Fixture::new()?;
    let mut coords = f.coords()?;
    let err = commit_sessions(
        &mut coords,
        &ShutdownLatch::new(),
        &ShutdownLatch::new(),
        |index, journal, record| {
            match record {
                ExecutionJournalRecord::SessionStart { .. } if index == 16 => {
                    f.slots[2].1.set_position(Decimal::ONE);
                    f.slots[3].2.set_open_orders(1);
                    f.slots[4].1.fail_next_account_queries(1);
                    bail!("injected startup failure")
                }
                ExecutionJournalRecord::CleanShutdown { .. } if index == 0 => {
                    bail!("injected CleanShutdown failure")
                }
                _ => {}
            }
            journal.append(record)?;
            if index == 1 && matches!(record, ExecutionJournalRecord::SessionStart { .. }) {
                journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                    client_id: "synthetic".into(),
                    order_id: None,
                    journal_ns: JournalNs(1),
                    http_status: Some(202),
                    status: None,
                })?;
            }
            Ok(())
        },
    )
    .await
    .unwrap_err();
    drop(coords);
    assert!(err.to_string().contains("[1, 2, 3, 4, 5]"));
    for index in 0..16 {
        assert_eq!(
            ExecutionJournal::check_clean_restart(&f.path(index)).is_err(),
            index < 5
        );
    }
    assert_eq!(
        crate::runtime::RecoveryJournal::inspect_recovery(&f.path(1))?
            .unresolved
            .len(),
        1
    );
    f.assert_no_dispatch();
    Ok(())
}

#[tokio::test]
async fn fetch_book_paced_retries_local_rate_budget_but_never_bypasses_outage_cooldown() {
    use crate::runtime::venue_port::{
        VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PacedTestPort {
        spec: VenueMarketSpec,
        calls: AtomicUsize,
        err_msg: &'static str,
        fail_times: usize,
    }

    #[async_trait]
    impl VenuePort for PacedTestPort {
        fn spec(&self) -> &VenueMarketSpec {
            &self.spec
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_times {
                bail!("{}", self.err_msg);
            }
            NormalizedLegBook::from_l1(
                now_ms,
                now_ms,
                Decimal::new(10_000, 2),
                Decimal::ONE,
                Decimal::new(10_002, 2),
                Decimal::ONE,
            )
        }
        async fn fetch_account(&self, _now_ms: u64) -> Result<VenueAccountState> {
            bail!("unused")
        }
        async fn submit_order(&self, _req: &VenueOrderReq) -> Result<VenueOrderResult> {
            bail!("unused")
        }
        async fn cancel_all(&self) -> Result<usize> {
            Ok(0)
        }
    }

    let spec = VenueMarketSpec {
        venue: VenueKind::TradeXyz,
        market: "xyz:SNDK".to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some("USDC".to_owned()),
        maker_fee_bps: 0.3,
        taker_fee_bps: 0.9,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    };

    // 1. Local rate-budget throttle retries cleanly and succeeds on attempt 3.
    let budget_port = PacedTestPort {
        spec: spec.clone(),
        calls: AtomicUsize::new(0),
        err_msg: "REST book fallback cooling down (rate budget)",
        fail_times: 2,
    };
    let book = fetch_book_paced(&budget_port).await.unwrap();
    assert_eq!(book.bid_px, Decimal::new(10_000, 2));
    assert_eq!(budget_port.calls.load(Ordering::SeqCst), 3);

    // 2. Real outage cooldown (502/429 backoff) fails fast immediately on attempt 1.
    let outage_port = PacedTestPort {
        spec,
        calls: AtomicUsize::new(0),
        err_msg: "REST book fallback cooling down (2000ms remaining)",
        fail_times: 5,
    };
    assert!(fetch_book_paced(&outage_port).await.is_err());
    assert_eq!(outage_port.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_signal_cancels_inflight_startup_flat_accounts_promptly() -> Result<()> {
    struct HangingAccountPort {
        spec: crate::runtime::venue_port::VenueMarketSpec,
    }
    #[async_trait::async_trait]
    impl VenuePort for HangingAccountPort {
        fn spec(&self) -> &crate::runtime::venue_port::VenueMarketSpec {
            &self.spec
        }
        async fn fetch_book(&self, _ms: u64) -> Result<NormalizedLegBook> {
            std::future::pending().await
        }
        async fn fetch_account(&self, _ms: u64) -> Result<VenueAccountState> {
            std::future::pending().await
        }
        async fn fetch_account_since(&self, _ms: u64, _f: Instant) -> Result<VenueAccountState> {
            std::future::pending().await
        }
        async fn submit_order(
            &self,
            _req: &crate::runtime::venue_port::VenueOrderReq,
        ) -> Result<crate::runtime::venue_port::VenueOrderResult> {
            bail!("unexpected submit")
        }
        async fn cancel_all(&self) -> Result<usize> {
            Ok(0)
        }
    }

    let dir = std::env::temp_dir().join(format!("pb-cancel-start-{}", uuid::Uuid::new_v4()));
    let p_spec = crate::strategy::pair_basis::test_support::test_spec(
        crate::runtime::venue_port::VenueKind::TradeXyz,
        "xyz:MU",
    );
    let h_spec = crate::strategy::pair_basis::test_support::test_spec(
        crate::runtime::venue_port::VenueKind::Entropy,
        "io:MU",
    );
    let cfg = crate::strategy::pair_basis::test_support::test_cfg(
        "xyz_io_mu",
        p_spec.clone(),
        h_spec.clone(),
    );
    let slots = vec![(
        cfg,
        HangingAccountPort { spec: p_spec },
        HangingAccountPort { spec: h_spec },
    )];
    let shutdown = ShutdownLatch::new();
    let trigger = shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        trigger.trigger();
    });
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        ..Default::default()
    };
    let started = Instant::now();
    let report = run_guarded_portfolio_loop_with_drain(
        "cancel_start",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.7,
            max_venue_leverage: 1.5,
        },
        slots,
        &opts,
        shutdown,
        ShutdownLatch::new(),
        |_, _, _| None,
    )
    .await?;
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(report.stop_reason, "startup_cancelled_shutdown");
    assert!(!report.session_started);
    assert!(!report.all_clean_shutdown_verified);
    assert!(!report.full_portfolio_flat_verified);
    assert_eq!(report.expected_pair_count, 1);
    assert_eq!(report.pair_count, 0);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "inflight flat_accounts must cancel promptly on shutdown signal"
    );
    Ok(())
}

#[test]
fn pre_session_exit_and_preflight_snapshot_age_guard_never_masquerade_as_full_flat() {
    let portfolio: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .unwrap();
    let drain_rep = pre_session_exit_report(&portfolio, 38, true, false);
    assert_eq!(drain_rep.stop_reason, "startup_cancelled_drain");
    assert!(!drain_rep.session_started);
    assert!(!drain_rep.all_clean_shutdown_verified);
    assert!(!drain_rep.full_portfolio_flat_verified);
    assert_eq!(drain_rep.expected_pair_count, 38);
    assert_eq!(drain_rep.pair_count, 0);

    assert!(preflight_account_snapshot_fresh(0));
    assert!(preflight_account_snapshot_fresh(
        PREFLIGHT_ACCOUNT_MAX_AGE_MS
    ));
    assert!(!preflight_account_snapshot_fresh(
        PREFLIGHT_ACCOUNT_MAX_AGE_MS + 1
    ));
}
