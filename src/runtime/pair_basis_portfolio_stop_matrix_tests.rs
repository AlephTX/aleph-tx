//! Synthetic venue requests, never exchange traffic or proof of shared-IP capacity.
use super::*;
use crate::runtime::venue_port::{RecoveryLookup, ShutdownObservationWindow, ShutdownOrderPool};

#[path = "pair_basis_portfolio_stop_http_tests.rs"]
mod http_lab;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Normal,
    LostAfterFill,
    RateLimit,
    // A gateway returning 429 need not prove the downstream order never filled.
    RateLimitAfterFill,
    Timeout,
    PartialFill,
    PartialRechecked,
    LostThenProven,
    TimeoutThenProven,
    PoolRecovered,
    PoolStillEmpty,
}

impl Fault {
    fn proven(self) -> bool {
        matches!(self, Self::LostThenProven | Self::TimeoutThenProven)
    }

    fn pool_probe(self) -> bool {
        matches!(self, Self::PoolRecovered | Self::PoolStillEmpty)
    }
}

#[derive(Clone)]
struct Leg {
    port: FenceCoalescingPort,
    fault: Fault,
    residual: bool,
    last_submit: Arc<Mutex<Option<Instant>>>,
    index: usize,
    wire: Option<Arc<http_lab::Lab>>,
}

#[async_trait]
impl VenuePort for Leg {
    fn spec(&self) -> &VenueMarketSpec {
        self.port.spec()
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        if let Some(wire) = &self.wire {
            wire.note_book(self.index);
        }
        let mut book = self.port.fetch_book(ms).await?;
        if self.residual && !self.port.sim.submitted_orders().is_empty() {
            // A new synthetic market event after the matched partial, never a
            // rewrite of a recorded book. Stale-book cases keep their own clock.
            book = mk_book(ms, "100.00", "100.02");
        }
        Ok(book)
    }
    async fn shutdown_order_pool(&self) -> Result<Option<ShutdownOrderPool>> {
        match &self.wire {
            Some(lab) if self.spec().venue == VenueKind::Arcus => {
                lab.order_pool(self.index).await.map(Some)
            }
            None if self.residual && self.spec().venue == VenueKind::Arcus => {
                Ok(Some(ShutdownOrderPool {
                    used: self.port.sim.submitted_orders().len() as u64,
                    cap: 2,
                    next_available_ms: Some(0),
                }))
            }
            _ => Ok(None),
        }
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        self.port.fetch_account(ms).await
    }
    async fn fetch_account_since(&self, ms: u64, fence: Instant) -> Result<VenueAccountState> {
        let account = self.port.fetch_account_since(ms, fence).await?;
        if let Some(wire) = &self.wire {
            let snapshot = wire
                .round(self.index, self.spec().venue, fence, false)
                .await?;
            assert_eq!(snapshot[self.index], account.position_qty);
            assert_eq!(account.open_orders_count, 0);
        }
        Ok(account)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.port.cancel_all().await
    }
    async fn cancel_all_since(&self, ms: u64, fence: Instant) -> Result<usize> {
        if let Some(wire) = &self.wire {
            wire.round(self.index, self.spec().venue, fence, true)
                .await?;
        }
        self.port.cancel_all_since(ms, fence).await
    }
    async fn shutdown_open_orders_absent_since(&self, ms: u64, fence: Instant) -> Result<usize> {
        let venue = self.spec().venue;
        self.port
            .shared
            .record_cancel_fence(venue.as_str(), fence)?;
        if let Some(wire) = &self.wire {
            wire.verify_no_orders(self.index, venue, fence).await?;
        }
        ensure!(self.port.sim.fetch_account(ms).await?.open_orders_count == 0);
        Ok(0)
    }
    fn shutdown_observed_position(&self, w: ShutdownObservationWindow) -> Option<Decimal> {
        self.wire
            .as_ref()?
            .observed_position(self.index, self.spec().venue, w)
    }
    async fn query_order_terminal(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        panic!("shutdown must use the bounded stop lookup")
    }
    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        _: Option<&str>,
        _: u32,
        _: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        match &self.wire {
            Some(wire) => wire.lookup(self.index, req).await,
            None => Ok(RecoveryLookup::Inconclusive),
        }
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        *self.last_submit.lock().unwrap() = Some(Instant::now());
        let sim = &self.port.sim;
        let prior = sim.submitted_orders();
        if !prior.is_empty() {
            assert!(self.residual && prior.len() == 1, "unexpected repeat");
            assert_ne!(prior[0].client_order_id, req.client_order_id);
            assert!(req.reduce_only && req.is_buy == prior[0].is_buy && req.qty == d("0.20"));
        }
        let expected = match self.fault {
            Fault::PartialRechecked if prior.is_empty() => Fault::PartialFill,
            Fault::PartialRechecked => Fault::Normal,
            Fault::LostThenProven => Fault::LostAfterFill,
            Fault::TimeoutThenProven => Fault::Timeout,
            Fault::RateLimitAfterFill => Fault::RateLimit,
            Fault::PoolRecovered => Fault::Normal,
            Fault::PoolStillEmpty => panic!("submitted into an exhausted order pool"),
            fault => fault,
        };
        let outcome = if let Some(wire) = &self.wire {
            let observed = wire.order(self.index, req).await?;
            assert_eq!(observed, expected);
            observed
        } else {
            expected
        };
        sim.push_outcome(match outcome {
            Fault::RateLimit if self.fault == Fault::RateLimitAfterFill => {
                SimOrderOutcome::FillFull
            }
            Fault::RateLimit => SimOrderOutcome::SubmitError("HTTP 429 Too Many Requests".into()),
            // A lost response after execution must leave the simulator and
            // the independent HTTP ledger with the same filled position.
            Fault::Timeout if self.fault == Fault::TimeoutThenProven => SimOrderOutcome::FillFull,
            Fault::Timeout => SimOrderOutcome::UncertainTimeout,
            Fault::PartialFill => SimOrderOutcome::FillRatio(d("0.5")),
            _ => SimOrderOutcome::FillFull,
        });
        let mut ack = sim.submit_order(req).await?;
        if self.fault == Fault::RateLimitAfterFill {
            assert!(sim.position().is_zero());
            anyhow::bail!("HTTP 429 Too Many Requests");
        }
        if outcome == Fault::LostAfterFill || self.fault == Fault::TimeoutThenProven {
            assert!(sim.position().is_zero());
            ack.status = VenueOrderStatus::UncertainTimeout;
            ack.filled_qty = Decimal::ZERO;
            ack.avg_fill_price = None;
            ack.exchange_order_id = None;
        }
        Ok(ack)
    }
}

async fn trial(
    fault: Fault,
    target: usize,
    wire: Option<Arc<http_lab::Lab>>,
) -> (usize, usize, Duration, Duration) {
    let shared = Arc::new(SharedVenueFenceBook::default());
    let last_submit = Arc::new(Mutex::new(None));
    let scratch = std::env::temp_dir().join(format!("pb-stop-partial-{}", uuid::Uuid::new_v4()));
    let path = scratch.join("slot.journal.jsonl");
    let limited = matches!(fault, Fault::RateLimit | Fault::RateLimitAfterFill);
    let check_omitted = limited && wire.is_some() && target == 30;
    let sibling_path = |i| scratch.join(format!("omitted-{i}.jsonl"));
    let mut coords = Vec::new();
    let mut ports = Vec::new();
    for (i, (base, p, h)) in build_38_slot_portfolio(shared.clone())
        .into_iter()
        .enumerate()
    {
        p.sim.set_position(d("0.40"));
        h.sim.set_position(d("-0.40"));
        ports.push((p.sim.clone(), h.sim.clone()));
        let leg = |port, index| Leg {
            port,
            index,
            wire: wire.clone(),
            residual: fault == Fault::PartialRechecked && i == target / 2,
            fault: if target == index {
                fault
            } else {
                Fault::Normal
            },
            last_submit: last_submit.clone(),
        };
        let journal = (((limited || fault == Fault::PartialRechecked) && i == target / 2)
            || (check_omitted && i > target / 2))
            .then(|| {
                if i == target / 2 {
                    std::fs::create_dir(&scratch).unwrap();
                }
                let file = if i == target / 2 {
                    path.clone()
                } else {
                    sibling_path(i)
                };
                let mut log =
                    aleph_exec::journal::ExecutionJournal::open_and_check_restart(&file).unwrap();
                log.write_session_start(
                    if base.config().primary.venue == VenueKind::Arcus {
                        "arcus_trade_xyz"
                    } else {
                        "trade_xyz_entropy"
                    },
                    "track02_pair_basis_portfolio",
                    base.config().pair_id.clone(),
                    aleph_domain::JournalNs(T0 * 1_000_000),
                )
                .unwrap();
                log
            });
        coords.push(
            PairBasisCoordinator::new(
                base.config().clone(),
                leg(p, i * 2),
                leg(h, i * 2 + 1),
                1000.0,
                utc_day_from_ms(T0),
                journal,
            )
            .unwrap(),
        );
    }
    let start = Instant::now();
    if let Some(lab) = &wire {
        lab.mark_stop(start);
    }
    let now_ms = || {
        let elapsed = if fault.pool_probe() || fault == Fault::PartialRechecked {
            start.elapsed().as_millis() as u64
        } else {
            0
        };
        T0 + 100 + elapsed
    };
    let (reports, errors) =
        reconcile::shutdown_and_verify_portfolio_since(&mut coords, None, now_ms, start, None)
            .await;
    let done = start.elapsed();
    let last = last_submit
        .lock()
        .unwrap()
        .expect("no test submission")
        .duration_since(start);
    assert!(last < Duration::from_secs(30) && done < Duration::from_secs(40));
    assert_eq!(reports.len(), 38);
    let expected_cancels = if fault == Fault::PoolStillEmpty { 5 } else { 6 };
    assert_eq!(shared.total_cancel_rounds(), expected_cancels);
    let mut submissions = 0;
    for (i, (p, h)) in ports.iter().enumerate() {
        let (primary, hedge) = (p.submitted_orders(), h.submitted_orders());
        if let Some(lab) = &wire {
            lab.verify(i, p.position(), h.position());
        }
        submissions += primary.len() + hedge.len();
        if reports[i].clean_shutdown_verified {
            assert!(p.position().is_zero() && h.position().is_zero());
        }
        if limited {
            // Independently model the downstream ledger at the exact wire cut.
            // A hedge can leave both positions flat without proving its terminal.
            let filled = target + usize::from(fault == Fault::RateLimitAfterFill);
            assert_eq!(reports[i].clean_shutdown_verified, i < target / 2);
            for (index, actual, expected, count) in [
                (2 * i, p.position(), d("0.40"), primary.len()),
                (2 * i + 1, h.position(), d("-0.40"), hedge.len()),
            ] {
                assert_eq!(count, usize::from(index <= target));
                assert_eq!(
                    actual,
                    if index < filled {
                        Decimal::ZERO
                    } else {
                        expected
                    }
                );
            }
        }
        if fault == Fault::PoolStillEmpty && i >= target / 2 {
            assert!(primary.is_empty() && hedge.is_empty());
            assert_eq!((p.position(), h.position()), (d("0.40"), d("-0.40")));
            assert!(!reports[i].clean_shutdown_verified);
        }
        if i == target / 2 && fault == Fault::PartialRechecked {
            assert_eq!(
                primary.iter().map(|o| o.qty).collect::<Vec<_>>(),
                [d("0.40"), d("0.20")]
            );
            assert_eq!(
                hedge.iter().map(|o| o.qty).collect::<Vec<_>>(),
                [d("0.20"), d("0.20")]
            );
            assert!(reports[i].clean_shutdown_verified);
            continue;
        }
        if i == target / 2 && fault != Fault::Normal && !fault.proven() && !fault.pool_probe() {
            let is_primary = target.is_multiple_of(2);
            assert_eq!(
                if is_primary {
                    primary.len()
                } else {
                    hedge.len()
                },
                1
            );
            if is_primary && fault != Fault::PartialFill {
                assert!(hedge.is_empty(), "dependent write without primary proof");
            }
            if fault == Fault::PartialFill && is_primary {
                assert_eq!(hedge.len(), 1);
                assert_eq!(hedge[0].qty, d("0.20"));
            }
            assert!(
                !reports[i].clean_shutdown_verified,
                "fault was not resolved"
            );
        }
    }
    let verified = reports.iter().filter(|r| r.clean_shutdown_verified).count();
    assert_eq!(verified + errors.len(), 38);
    match fault {
        Fault::Normal | Fault::LostThenProven | Fault::TimeoutThenProven | Fault::PoolRecovered => {
            assert_eq!((verified, submissions), (38, 76))
        }
        Fault::PartialRechecked => {
            assert_eq!((verified, submissions), (38, 78));
            drop(coords);
            let log = aleph_exec::journal::ExecutionJournal::open_and_check_restart(&path).unwrap();
            assert_eq!(log.unresolved_count(), 0);
            drop(log);
            std::fs::remove_dir_all(&scratch).unwrap();
        }
        Fault::PoolStillEmpty => assert_eq!((verified, submissions), (target / 2, target)),
        Fault::RateLimit | Fault::RateLimitAfterFill => {
            assert_eq!((verified, submissions), (target / 2, target + 1));
            drop(coords);
            let blocked = aleph_exec::journal::ExecutionJournal::check_clean_restart(&path)
                .expect_err("unproved 429 submission permitted restart");
            assert!(blocked.to_string().contains("unresolved intents (1)"));
            let raw = std::fs::read_to_string(&path).unwrap();
            let last: serde_json::Value =
                serde_json::from_str(raw.lines().next_back().unwrap()).unwrap();
            assert_eq!(last["event"], "shutdown_unverified");
            assert_eq!(last["unresolved_count"], 1);
            assert!(
                !last["reason"]
                    .as_str()
                    .unwrap()
                    .contains("arcus_fenced_pair_")
            );
            if check_omitted {
                assert_eq!(
                    errors
                        .iter()
                        .filter(|e| e.contains("arcus_fenced_pair_unchanged"))
                        .count(),
                    22
                );
                for i in 16..38 {
                    let file = sibling_path(i);
                    assert!(
                        aleph_exec::journal::ExecutionJournal::check_clean_restart(&file).is_err()
                    );
                    let raw = std::fs::read_to_string(file).unwrap();
                    let records: Vec<serde_json::Value> = raw
                        .lines()
                        .map(|line| serde_json::from_str(line).unwrap())
                        .collect();
                    assert_eq!(records.len(), 2);
                    assert_eq!(records[1]["event"], "shutdown_unverified");
                    assert_eq!(records[1]["unresolved_count"], 0);
                    assert!(
                        records[1]["reason"]
                            .as_str()
                            .unwrap()
                            .contains("arcus_fenced_pair_unchanged")
                    );
                }
            } else if target >= 30 && target.is_multiple_of(2) && wire.is_none() {
                // No shared final cache or journal on the omitted markets.
                assert_eq!(
                    errors
                        .iter()
                        .filter(|e| e.contains("arcus_fenced_pair_unknown"))
                        .count(),
                    37 - target / 2
                );
            }
            std::fs::remove_dir_all(&scratch).unwrap();
        }
        _ => assert_eq!(verified, 37),
    }
    (verified, submissions, last, done)
}

#[tokio::test]
async fn stop_matrix_rechecks_one_terminal_partial_at_each_primary_slot() {
    // Exercise one residual at a time. This does not assume the shared
    // recovery allowance could cover 38 partials in the same stop.
    for target in (0..76).step_by(2) {
        let (verified, submissions, _, _) = trial(Fault::PartialRechecked, target, None).await;
        assert_eq!((verified, submissions), (38, 78), "primary leg {target}");
    }
}

#[tokio::test]
async fn stop_matrix_sweeps_every_leg_without_false_flat_proof() {
    for fault in [
        Fault::Normal,
        Fault::LostAfterFill,
        Fault::RateLimit,
        Fault::RateLimitAfterFill,
        Fault::Timeout,
        Fault::PartialFill,
    ] {
        let n = if fault == Fault::Normal { 1 } else { 76 };
        let mut clean = Vec::new();
        let mut writes = Vec::new();
        let (mut last, mut done) = (Duration::ZERO, Duration::ZERO);
        for target in 0..n {
            let (c, w, l, d) = trial(fault, target, None).await;
            clean.push(c);
            writes.push(w);
            last = last.max(l);
            done = done.max(d);
        }
        eprintln!(
            "simulated {fault:?} n={n} verified={}..{} submissions={}..{} last_us={} done_us={}",
            clean.iter().min().unwrap(),
            clean.iter().max().unwrap(),
            writes.iter().min().unwrap(),
            writes.iter().max().unwrap(),
            last.as_micros(),
            done.as_micros()
        );
    }
}
