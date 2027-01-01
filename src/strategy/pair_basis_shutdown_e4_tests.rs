//! The independent test receiver sees only redacted datagrams. Exercise actual
//! shutdown journal and lookup decisions against an in-memory matcher.
use super::*;
use crate::order_budget::rest_load::{self, e4_boundary, with_test_sender};
use crate::strategy::pair_basis::ShutdownBudget;
use std::os::unix::net::UnixDatagram;

struct Pipe(PathBuf, UnixDatagram);

impl Pipe {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/aleph-e4-{}.sock", uuid::Uuid::new_v4()));
        let reader = UnixDatagram::bind(&path).unwrap();
        reader.set_nonblocking(true).unwrap();
        Self(path, reader)
    }

    fn drain(&self) -> Vec<Vec<u8>> {
        let mut frames = vec![];
        let mut buf = [0; 49];
        loop {
            match self.1.recv(&mut buf) {
                Ok(n) => frames.push(buf[..n].to_vec()),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return frames,
                Err(e) => panic!("test receiver: {e}"),
            }
        }
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn number(frame: &[u8], start: usize) -> u64 {
    u64::from_be_bytes(frame[start..start + 8].try_into().unwrap())
}

struct Metered(LostReply);

#[async_trait]
impl VenuePort for Metered {
    fn spec(&self) -> &VenueMarketSpec {
        self.0.spec()
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        self.0.fetch_book(ms).await
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        self.0.fetch_account(ms).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.0.cancel_all().await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.0.submit_order(req).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        before(req, Some(42))?;
        if self.spec().venue == VenueKind::Arcus {
            rest_load::arcus_action("/v1/placeOrder");
        } else {
            rest_load::hl_action(1, "order");
        }
        self.submit_order(req).await
    }
    fn observe_fenced_ioc(
        &self,
        q: &crate::runtime::venue_port::FencedIoc,
    ) -> Option<crate::runtime::venue_port::FencedObservation> {
        assert_eq!(self.0.fault, "limit_header");
        assert_eq!(q.market, 42);
        assert_eq!(
            q.reported_fill,
            self.0.response.lock().unwrap().as_ref().unwrap().filled_qty
        );
        Some(crate::runtime::venue_port::FencedObservation::Partial)
    }
    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market: u32,
        ns: JournalNs,
    ) -> Result<RecoveryLookup> {
        self.0.recovery_lookup(req, oid, market, ns).await
    }
}

#[tokio::test]
async fn e4_orders_link_exact_meter_stamps_and_only_journaled_terminals() -> Result<()> {
    for (fault, phases, journal) in [
        ("normal", &[1, 5][..], true),
        ("transport", &[1, 2, 6], true),
        ("submit_429", &[1, 4], true),
        ("limit_header", &[1, 4], true),
        ("limit_filled", &[1, 4], true),
        ("limit_rejected", &[1, 4], true),
        ("lookup_limit_filled", &[1, 2], true),
        ("not_found", &[1, 2], true),
        ("cid", &[1, 2], true),
        ("malformed", &[1], true),
        ("normal", &[], false),
    ] {
        let attempts = Pipe::new();
        let events = Pipe::new();
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "TEST-USD");
        cfg.primary.settlement_currency = None;
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        p.set_position(Decimal::new(4, 1));
        h.set_position(Decimal::new(-4, 1));
        // A valid partial primary still allows a proportionate reduction. The
        // hedge's terminal must carry its own stamp and its own fraction.
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
        let (dir, j) = temp_journal("wire_proof", T);
        let mut coord = PairBasisCoordinator::new(
            cfg,
            Metered(lose(&p, &h, fault)),
            Metered(lose(&h, &p, "normal")),
            400.,
            20_000,
            journal.then_some(j),
        )?;
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        budget.set_e4_slot(15);
        with_test_sender(&attempts.0, &events.0, async {
            e4_boundary(1);
            assert!(coord.flatten_for_shutdown_in(T, &mut budget).await.is_err());
            e4_boundary(4);
            e4_boundary(5);
            e4_boundary(3);
        })
        .await;
        if fault == "limit_header" {
            let verdict = coord
                .finalize_clean_shutdown_verification(
                    T + 1,
                    (Ok(0), Ok(0)),
                    (p.fetch_account(T + 1).await, h.fetch_account(T + 1).await),
                )
                .unwrap_err();
            assert!(
                verdict
                    .to_string()
                    .contains("arcus_fenced_ws_observation_only:primary:partial:partial")
            );
            assert!(budget.is_rate_limited(VenueKind::Arcus));
            assert_eq!(coord.journal.as_ref().unwrap().unresolved_count(), 1);
            assert!(h.submitted_orders().is_empty());
        }
        let meter = attempts.drain();
        let mut stream = events.drain();
        let start = stream.remove(0);
        assert_eq!(start.len(), 13);
        assert_eq!(&start[..4], b"AE44");
        assert_eq!(start[12], 1);
        let mut ns = number(&start, 4);
        let hedged = matches!(fault, "normal" | "transport");
        assert_eq!(meter.len(), 1 + usize::from(hedged));
        for (i, attempt) in meter.iter().enumerate() {
            assert_eq!(attempt.len(), 25);
            assert_eq!(&attempt[..4], b"AE41");
            assert_eq!(number(attempt, 4), i as u64 + 1);
            assert_eq!(attempt[20], [12, 2][i]);
            let expected = if i == 1 && journal {
                &[1, 5][..]
            } else {
                phases
            };
            for &phase in expected {
                let row = stream.remove(0);
                assert_eq!(row.len(), 48);
                assert_eq!(&row[..4], b"AE43");
                assert_eq!(&row[4..20], &attempt[4..20]);
                assert_eq!(&row[28..32], &[attempt[20], 15, i as u8, phase]);
                let at = number(&row, 20);
                assert!(at >= ns && at >= number(attempt, 12));
                ns = at;
                let parts = if phase < 5 {
                    (0, 0)
                } else if i == 0 {
                    (2, 1)
                } else {
                    (1, 1)
                };
                assert_eq!((number(&row, 32), number(&row, 40)), parts);
            }
        }
        assert_eq!(stream.len(), 3);
        for (row, phase) in stream.iter().zip([4, 5, 3]) {
            assert_eq!(row.len(), 13);
            assert_eq!(&row[..4], b"AE44");
            assert_eq!(row[12], phase);
            assert!(number(row, 4) >= ns);
            ns = number(row, 4);
        }
        drop(coord);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn e4_orders_exclude_other_actions_and_do_not_guess_across_duplicate_writes() {
    use rest_load::StopOrderTrace;
    let attempts = Pipe::new();
    let events = Pipe::new();
    with_test_sender(&attempts.0, &events.0, async {
        rest_load::hl_action(1, "order");
        let trace = StopOrderTrace::new(Some(3), false, false);
        trace.arm();
        trace
            .scope(async {
                rest_load::hl_action(1, "cancel");
                rest_load::hl_action(1, "cancelByCloid");
                rest_load::hl_action(2, "order");
                rest_load::arcus_action("/v1/modifyOrder");
                rest_load::arcus_action("/v1/cancelOrder");
                rest_load::hl_action(1, "order");
                rest_load::hl_action(1, "order");
            })
            .await;
        trace.terminal(Decimal::ONE, Decimal::ONE, false);
        e4_boundary(2);
    })
    .await;
    let meter = attempts.drain();
    let stream = events.drain();
    assert_eq!(meter.len(), 8);
    assert_eq!(stream.len(), 2);
    assert_eq!(&stream[0][4..20], &meter[6][4..20]);
    assert_eq!(stream[0][31], 1);
    assert_eq!(stream[1][12], 2);
}

#[tokio::test]
async fn e4_orders_isolate_interleaved_submissions_and_drop_unmetered_terminals() {
    use rest_load::{ReceiptGap, StopOrderTrace};
    let attempts = Pipe::new();
    let events = Pipe::new();
    let submit = |slot, arcus| async move {
        let trace = StopOrderTrace::new(Some(slot), arcus, arcus);
        trace.arm();
        trace
            .scope(async {
                tokio::task::yield_now().await;
                if arcus {
                    rest_load::arcus_action("/v1/placeOrder");
                } else {
                    rest_load::hl_action(1, "order");
                }
                tokio::task::yield_now().await;
            })
            .await;
        trace.gap(ReceiptGap::Deadline);
        trace.terminal(Decimal::ONE, Decimal::ZERO, true);
    };
    with_test_sender(&attempts.0, &events.0, async {
        // The ordinary order runs between arming the first trace and its write.
        tokio::join!(
            biased;
            submit(11, false),
            async { rest_load::hl_action(1, "order") },
            submit(12, true)
        );
        let meter = attempts.drain();
        let stream = events.drain();
        assert_eq!(meter.len(), 3);
        assert_eq!(stream.len(), 6);
        for (attempt, slot, hedge, kind) in [(&meter[1], 11, 0, 2), (&meter[2], 12, 1, 12)] {
            assert_eq!(attempt[20], kind);
            let rows: Vec<_> = stream.iter().filter(|row| row[29] == slot).collect();
            assert_eq!(rows.len(), 3);
            for (row, phase) in rows.iter().zip([1, 3, 6]) {
                assert_eq!(&row[4..20], &attempt[4..20]);
                assert_eq!(&row[28..32], &[kind, slot, hedge, phase]);
                assert_eq!(number(row, 32), u64::from(phase == 6));
                assert_eq!(number(row, 40), 0);
            }
        }
        std::fs::remove_file(&attempts.0).unwrap();
        submit(13, true).await;
        assert!(events.drain().is_empty());
    })
    .await;
}

#[tokio::test]
async fn e4_boundary_after_strictly_orders_phase5_after_phase4() {
    let attempts = Pipe::new();
    let events = Pipe::new();
    with_test_sender(&attempts.0, &events.0, async {
        let p4 = rest_load::e4_boundary(4).expect("phase 4 timestamp");
        let p5 = rest_load::e4_boundary_after(5, Some(p4)).expect("phase 5 timestamp");
        assert!(
            p5 > p4,
            "phase 5 ({p5}) must strictly exceed phase 4 ({p4})"
        );
        let frames = events.drain();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0][12], 4);
        assert_eq!(frames[1][12], 5);
        assert!(number(&frames[1], 4) > number(&frames[0], 4));
    })
    .await;
}
