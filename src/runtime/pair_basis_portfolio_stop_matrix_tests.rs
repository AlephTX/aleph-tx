//! Synthetic venue requests, never exchange traffic or proof of shared-IP capacity.
use super::*;
use crate::runtime::venue_port::RecoveryLookup;

#[path = "pair_basis_portfolio_stop_http_tests.rs"]
mod http_lab;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Normal,
    LostAfterFill,
    RateLimit,
    Timeout,
    PartialFill,
    LostThenProven,
    TimeoutThenProven,
}

impl Fault {
    fn proven(self) -> bool {
        matches!(self, Self::LostThenProven | Self::TimeoutThenProven)
    }
}

#[derive(Clone)]
struct Leg {
    port: FenceCoalescingPort,
    fault: Fault,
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
        self.port.fetch_book(ms).await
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
        assert!(sim.submitted_orders().is_empty(), "unexpected second write");
        let outcome = if let Some(wire) = &self.wire {
            wire.order(self.index, req).await?
        } else {
            self.fault
        };
        let expected = match self.fault {
            Fault::LostThenProven => Fault::LostAfterFill,
            Fault::TimeoutThenProven => Fault::Timeout,
            fault => fault,
        };
        assert_eq!(outcome, expected);
        sim.push_outcome(match self.fault {
            Fault::RateLimit => SimOrderOutcome::SubmitError("HTTP 429 Too Many Requests".into()),
            Fault::Timeout => SimOrderOutcome::UncertainTimeout,
            Fault::PartialFill => SimOrderOutcome::FillRatio(d("0.5")),
            _ => SimOrderOutcome::FillFull,
        });
        let mut ack = sim.submit_order(req).await?;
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
            fault: if target == index {
                fault
            } else {
                Fault::Normal
            },
            last_submit: last_submit.clone(),
        };
        coords.push(
            PairBasisCoordinator::new(
                base.config().clone(),
                leg(p, i * 2),
                leg(h, i * 2 + 1),
                1000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap(),
        );
    }
    let start = Instant::now();
    if let Some(lab) = &wire {
        lab.mark_stop(start);
    }
    let (reports, errors) =
        reconcile::shutdown_and_verify_portfolio_since(&mut coords, None, || T0 + 100, start, None)
            .await;
    let done = start.elapsed();
    let last = last_submit
        .lock()
        .unwrap()
        .expect("no test submission")
        .duration_since(start);
    assert!(last < Duration::from_secs(30) && done < Duration::from_secs(40));
    assert_eq!(reports.len(), 38);
    assert_eq!(shared.total_cancel_rounds(), 6);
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
        if i == target / 2 && fault != Fault::Normal && !fault.proven() {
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
        Fault::Normal | Fault::LostThenProven | Fault::TimeoutThenProven => {
            assert_eq!((verified, submissions), (38, 76))
        }
        Fault::RateLimit => assert_eq!(verified, target / 2),
        _ => assert_eq!(verified, 37),
    }
    (verified, submissions, last, done)
}

#[tokio::test]
async fn stop_matrix_sweeps_every_leg_without_false_flat_proof() {
    for fault in [
        Fault::Normal,
        Fault::LostAfterFill,
        Fault::RateLimit,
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
