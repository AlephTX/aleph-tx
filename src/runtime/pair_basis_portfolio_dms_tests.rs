//! Synthetic shared-account DMS cleanup after the 38-slot verification pass.
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Ok,
    Limited,
    Stall,
}

#[derive(Clone)]
struct DmsProbe {
    inner: FenceCoalescingPort,
    reply: Reply,
    attempts: Arc<AtomicUsize>,
}

#[async_trait]
impl VenuePort for DmsProbe {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(ms).await
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        self.inner.fetch_account(ms).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
    async fn submit_order(&self, _: &VenueOrderReq) -> Result<VenueOrderResult> {
        panic!("an already-flat stop must not place orders")
    }
    fn supports_passive_dms(&self) -> bool {
        true
    }
    async fn disarm_passive_dms_after_clean_shutdown(&self, clean: bool) -> Result<()> {
        assert!(clean);
        self.attempts.fetch_add(1, Ordering::SeqCst);
        match self.reply {
            Reply::Ok => Ok(()),
            Reply::Limited => anyhow::bail!("HTTP 429 synthetic detail"),
            Reply::Stall => std::future::pending().await,
        }
    }
}

fn portfolio(
    arcus: Reply,
    hl: Reply,
    counters: &[Arc<AtomicUsize>; 2],
) -> Vec<PairBasisCoordinator<DmsProbe, DmsProbe>> {
    build_38_slot_portfolio(Arc::new(SharedVenueFenceBook::default()))
        .into_iter()
        .map(|(base, p, h)| {
            let wrap = |inner: FenceCoalescingPort| {
                let family = inner.spec().venue.is_hyperliquid_family();
                DmsProbe {
                    inner,
                    reply: if family { hl } else { arcus },
                    attempts: counters[usize::from(family)].clone(),
                }
            };
            PairBasisCoordinator::new(
                base.config().clone(),
                wrap(p),
                wrap(h),
                1000.,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap()
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_429_fences_remaining_ports_in_domain() {
    let counters = Default::default();
    let mut coords = portfolio(Reply::Limited, Reply::Ok, &counters);
    let (slots, failures) =
        reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0).await;
    assert_eq!(counters[0].load(Ordering::SeqCst), 1);
    assert_eq!(counters[1].load(Ordering::SeqCst), 53);
    assert!(slots.iter().all(|slot| !slot.clean_shutdown_verified));
    assert_eq!(failures.len(), 38);
    assert!(
        failures
            .iter()
            .all(|err| err.contains("passive_dms_disarm_unverified")
                && !err.contains("synthetic detail"))
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_hl_family_and_arcus_fail_independently() {
    let counters = Default::default();
    let mut coords = portfolio(Reply::Limited, Reply::Limited, &counters);
    let (_, failures) = reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0).await;
    assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), [1, 1]);
    assert_eq!(failures.len(), 38);
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_uses_original_deadline_even_for_a_stalled_lease() {
    use crate::strategy::pair_basis::ShutdownBudget;
    let counters = Default::default();
    let mut coords = portfolio(Reply::Stall, Reply::Ok, &counters);
    let start = ShutdownBudget::mono_now();
    let (_, failures) = tokio::time::timeout(
        Duration::from_secs(66),
        reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0),
    )
    .await
    .expect("stalled DMS must be bounded");
    let elapsed = ShutdownBudget::mono_now().duration_since(start);
    assert!((Duration::from_secs(65)..Duration::from_secs(66)).contains(&elapsed));
    assert_eq!(counters[0].load(Ordering::SeqCst), 1);
    assert_eq!(counters[1].load(Ordering::SeqCst), 30);
    assert_eq!(failures.len(), 38);
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_incomplete_roster_does_not_touch_leases() {
    let counters = Default::default();
    let mut coords = portfolio(Reply::Ok, Reply::Ok, &counters);
    let (_, failures) = reconcile::shutdown_and_verify_portfolio_observed(
        &mut coords[..37],
        None,
        || T0,
        crate::strategy::pair_basis::ShutdownBudget::mono_now(),
        None,
        false,
        38,
    )
    .await;
    assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), [0, 0]);
    assert!(!failures.is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_must_finish_before_clean_journal() -> Result<()> {
    use aleph_domain::JournalNs;
    use aleph_exec::journal::ExecutionJournal;
    for reply in [Reply::Limited, Reply::Ok] {
        let path = std::env::temp_dir().join(format!("dms-{}.jsonl", uuid::Uuid::new_v4()));
        let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
        journal.write_session_start("pair_basis", "test", "dms", JournalNs(T0 * 1_000_000))?;
        let counters = Default::default();
        let base = portfolio(reply, Reply::Ok, &counters).pop().unwrap();
        let mut coords = [PairBasisCoordinator::new(
            base.config().clone(),
            base.primary_port().clone(),
            base.hedge_port().clone(),
            1_000.,
            utc_day_from_ms(T0),
            Some(journal),
        )?];
        let (slots, failures) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0).await;
        drop(coords);
        assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), [1, 1]);
        assert_eq!(slots[0].clean_shutdown_verified, reply == Reply::Ok);
        assert_eq!(failures.is_empty(), reply == Reply::Ok);
        assert_eq!(
            ExecutionJournal::check_clean_restart(&path).is_ok(),
            reply == Reply::Ok
        );
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_respects_inherited_fence_before_any_call() {
    use crate::strategy::pair_basis::ShutdownBudget;
    let counters = Default::default();
    let coords = portfolio(Reply::Ok, Reply::Ok, &counters);
    let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), coords.len());
    budget.rate_limited(VenueKind::Entropy);
    assert!(!reconcile::disarm_passive_dms(&coords, &mut budget).await);
    assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), [23, 0]);
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_single_pair_uses_the_same_lease_gate() {
    use crate::strategy::pair_basis::ShutdownBudget;
    for (reply, blocked, expected) in [
        (Reply::Ok, false, [1, 1]),
        (Reply::Limited, false, [1, 1]),
        (Reply::Ok, true, [0, 0]),
    ] {
        let counters = Default::default();
        let mut slot = portfolio(reply, Reply::Ok, &counters).pop().unwrap();
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        if blocked {
            budget.rate_limited(VenueKind::Arcus);
        }
        let result = reconcile::verify_single_after_shutdown(&mut slot, || T0, &mut budget).await;
        assert_eq!(result.is_ok(), reply == Reply::Ok && !blocked);
        assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), expected);
        assert_eq!(
            budget.is_rate_limited(VenueKind::Arcus),
            reply == Reply::Limited || blocked
        );
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_wall_clock_recovery_cannot_hide_a_skipped_check() {
    use crate::strategy::pair_basis::ShutdownBudget;
    // List start and 2 cancels, account start and 2 reads, window end,
    // then the pre-disarm check and (only when safe) its completion.
    for rollback in 2..=9 {
        let counters = Default::default();
        let mut slot = portfolio(Reply::Ok, Reply::Ok, &counters).pop().unwrap();
        let calls = AtomicUsize::new(0);
        let clock = || T0 - u64::from(calls.fetch_add(1, Ordering::SeqCst) + 1 == rollback);
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        let err = reconcile::verify_single_after_shutdown(&mut slot, clock, &mut budget)
            .await
            .unwrap_err();
        let expected = if rollback == 8 {
            "account_outside_shutdown_round"
        } else {
            "shutdown_clock_regression"
        };
        assert!(err.to_string().contains(expected), "{err}");
        assert_eq!(
            counters.map(|c| c.load(Ordering::SeqCst)),
            [usize::from(rollback == 9); 2]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_disarm_portfolio_rejects_transient_sweep_clock_rollback() {
    let counters = Default::default();
    let mut coords = portfolio(Reply::Ok, Reply::Ok, &counters);
    let calls = AtomicUsize::new(0);
    // The first cancel samples an earlier wall time. All later reads recover.
    let clock = || T0 - u64::from(calls.fetch_add(1, Ordering::SeqCst) == 1);
    let (slots, failures) =
        reconcile::shutdown_and_verify_portfolio(&mut coords, None, clock).await;
    assert_eq!(counters.map(|c| c.load(Ordering::SeqCst)), [0, 0]);
    assert!(slots.iter().all(|s| !s.clean_shutdown_verified));
    assert_eq!(failures.len(), 38);
    assert!(
        failures
            .iter()
            .all(|s| s.contains("shutdown_clock_regression"))
    );
}
