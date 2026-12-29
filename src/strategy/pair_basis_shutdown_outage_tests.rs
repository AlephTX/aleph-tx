use super::{PairBasisCoordinator, safe_single_leg_flatten_qty};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    BeforeSend, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::PairBasisConfig;
use crate::strategy::pair_basis::test_support::{test_book_sz, test_cfg, test_spec};
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournal;
use anyhow::{Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const T0: u64 = 1_700_000_000_000;

fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some("USDC".to_owned());
    s.step_size = Decimal::new(1, 2);
    s.min_order_size = Decimal::new(1, 2);
    s.min_order_notional_usd = 10.0;
    s
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_book_sz(ts, bid, "50", ask, "50")
}

fn cfg_for(pair_id: &str, primary: VenueMarketSpec, hedge: VenueMarketSpec) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, primary, hedge);
    // These fixtures exercise outages and partial fills up to 0.35 × $390.
    // The shutdown proof matrix separately asserts refusal at the $20 cap.
    cfg.max_order_usd = 150.0;
    cfg
}

struct FailBookOrSubmitPort {
    inner: SimVenuePort,
    fail_book: Arc<AtomicBool>,
    fail_pre_send: Arc<AtomicBool>,
    book_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl VenuePort for FailBookOrSubmitPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.book_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_book.load(Ordering::SeqCst) {
            bail!("HTTP 502 Bad Gateway");
        }
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.inner.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.fail_pre_send.load(Ordering::SeqCst) {
            bail!("local signer failure before wire");
        }
        self.inner.submit_order(req).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        if self.fail_pre_send.load(Ordering::SeqCst) {
            bail!("local signer failure before wire");
        }
        self.inner.submit_with_journal(req, before_send).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
}

#[test]
fn safe_single_leg_flatten_qty_truth_table() {
    let d = |s: &str| s.parse::<Decimal>().unwrap();
    // Balanced opposite-sign hedges -> preserve 100%
    assert_eq!(safe_single_leg_flatten_qty(d("-0.16"), d("0.16")), d("0"));
    assert_eq!(safe_single_leg_flatten_qty(d("0.16"), d("-0.16")), d("0"));
    // Under-hedged healthy leg -> preserve 100%
    assert_eq!(safe_single_leg_flatten_qty(d("-0.10"), d("0.16")), d("0"));
    // Excess on healthy leg -> flatten ONLY unhedged excess
    assert_eq!(
        safe_single_leg_flatten_qty(d("-0.30"), d("0.16")),
        d("0.14")
    );
    assert_eq!(
        safe_single_leg_flatten_qty(d("0.35"), d("-0.20")),
        d("0.15")
    );
    // Unhedged (other leg flat) -> flatten full healthy leg
    assert_eq!(safe_single_leg_flatten_qty(d("-0.16"), d("0")), d("0.16"));
    // Same-sign double directional exposure -> flatten full healthy leg
    assert_eq!(
        safe_single_leg_flatten_qty(d("-0.16"), d("-0.16")),
        d("0.16")
    );
    assert_eq!(safe_single_leg_flatten_qty(d("0.16"), d("0.05")), d("0.16"));
    // Flat healthy leg -> 0
    assert_eq!(safe_single_leg_flatten_qty(d("0"), d("0.16")), d("0"));
}

#[tokio::test]
async fn incident_0933z_hl_502_outage_preserves_arcus_hedge_instead_of_creating_naked_exposure() {
    let primary = spec(VenueKind::Arcus, "CBRS-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:CBRS");
    let cfg = cfg_for("arcus_xyz_cbrs", primary.clone(), hedge.clone());
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_book(book(T0, "142.50", "142.60"));
    h.set_book(book(T0, "142.50", "142.60"));
    p.set_position(Decimal::new(-16, 2));
    h.set_position(Decimal::new(16, 2));
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    coord
        .core
        .reconcile_positions(Decimal::new(-16, 2), Decimal::new(16, 2), T0, T0, T0);

    // Exact 09:33Z replay: Arcus cancel+account succeed (-0.16), HL pre-cancel listing returns 502.
    let (dispatched, res) = coord
        .flatten_prepared_for_shutdown(
            T0 + 1_000,
            &(
                Ok(0),
                Err(anyhow::anyhow!("Hyperliquid pre-cancel listing")),
            ),
            &(
                Ok(p.fetch_account(T0 + 1_000).await.unwrap()),
                Err(anyhow::anyhow!("Hyperliquid DEX account verification")),
            ),
        )
        .await;
    assert!(!dispatched, "must NOT dispatch Arcus flatten into HL 502");
    assert!(res.is_err());
    assert!(coord.is_halted());
    assert_eq!(p.position(), Decimal::new(-16, 2));
    assert!(p.submitted_orders().is_empty());
    assert_eq!(coord.core().inv_primary(), Decimal::new(-16, 2));
    assert_eq!(coord.core().inv_hedge(), Decimal::new(16, 2));
}

#[tokio::test]
async fn shutdown_outage_never_sizes_from_peer_cache_even_with_apparent_excess() -> Result<()> {
    for err in ["HTTP 502", "HTTP 503"] {
        for cached in [Decimal::new(16, 2), Decimal::ZERO, Decimal::new(-16, 2)] {
            for actual in [cached, Decimal::new(30, 2)] {
                let (cfg, p, h) = guard_pair()?;
                h.set_position(actual);
                let mut c =
                    PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
                c.core.reconcile_positions(p.position(), cached, T0, T0, T0);
                let before = (p.position(), h.position());
                let (sent, result) = c
                    .flatten_prepared_for_shutdown(
                        T0,
                        &(Ok(0), Ok(0)),
                        &(p.fetch_account(T0).await, Err(anyhow::anyhow!(err))),
                    )
                    .await;
                assert!(
                    !sent && result.is_err() && c.is_halted(),
                    "{err}/{cached}/{actual}"
                );
                assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
                assert_eq!((p.book_queries(), h.book_queries()), (0, 0));
                assert_eq!((p.position(), h.position()), before);
                assert_eq!(c.core().inv_hedge(), cached);
            }
        }
    }
    Ok(())
}

fn guard_pair() -> Result<(PairBasisConfig, SimVenuePort, SimVenuePort)> {
    let primary = spec(VenueKind::Arcus, "MRNA-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:MRNA");
    let cfg = cfg_for("guard_mrna", primary.clone(), hedge.clone());
    let p = SimVenuePort::new(primary, 200.)?;
    let h = SimVenuePort::new(hedge, 200.)?;
    for port in [&p, &h] {
        port.set_book(book(T0, "239.70", "239.80"));
    }
    p.set_position(Decimal::new(-30, 2));
    h.set_position(Decimal::new(30, 2));
    Ok((cfg, p, h))
}

#[tokio::test]
async fn shutdown_guard_refuses_pending_before_first_order_and_false_clean() -> Result<()> {
    use aleph_exec::journal::ExecutionJournalRecord;
    for fault in ["different_intent", "position", "reconcile"] {
        let (cfg, p, h) = guard_pair()?;
        let dir = std::env::temp_dir().join(format!("pb-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let mut j = ExecutionJournal::open_and_check_restart(&dir.join("journal.jsonl"))?;
        j.write_session_start("pair_basis", "test", fault, JournalNs(T0 * 1_000_000))?;
        if fault == "different_intent" {
            j.append(&ExecutionJournalRecord::IntentPendingCreate {
                client_id: "earlier-unrelated-order".into(),
                market_id: 42,
                venue: "trade_xyz".into(),
                side: "buy".into(),
                qty: "0.2".into(),
                price: "239.70".into(),
                journal_ns: JournalNs(T0 * 1_000_000),
                kind: None,
            })?;
        }
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, Some(j))?;
        c.pending_position_confirmation = fault == "position";
        c.pending_reconcile_verification = fault == "reconcile";
        assert!(c.flatten_for_shutdown(T0).await.is_err(), "{fault}");
        assert!(c.is_halted() && !c.shutdown_dispatched());
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        assert_eq!((p.book_queries(), h.book_queries()), (0, 0));
        assert_eq!(
            c.journal.as_ref().unwrap().unresolved_count(),
            usize::from(fault == "different_intent")
        );
        p.set_position(Decimal::ZERO);
        h.set_position(Decimal::ZERO);
        assert!(c.verify_clean_shutdown(T0 + 1).await.is_err());
        drop(c);
        assert!(ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl")).is_err());
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_guard_rejects_bad_round_and_conflicting_inventory() -> Result<()> {
    for primary in [true, false] {
        for fault in ["stale", "future", "orders", "unauthoritative", "false_flat"] {
            let (cfg, p, h) = guard_pair()?;
            let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
            c.core
                .reconcile_positions(p.position(), h.position(), T0, T0, T0);
            let (mut a, mut b) = (p.fetch_account(T0).await?, h.fetch_account(T0).await?);
            let bad = if primary { &mut a } else { &mut b };
            match fault {
                "stale" => bad.observed_at_ms -= 1,
                "future" => bad.observed_at_ms += 1,
                "orders" => bad.open_orders_count = 1,
                "unauthoritative" => bad.is_authoritative = false,
                _ => bad.position_qty = Decimal::ZERO,
            }
            let (sent, res) = c
                .flatten_prepared_for_shutdown(T0, &(Ok(0), Ok(0)), &(Ok(a), Ok(b)))
                .await;
            assert!(!sent && res.is_err() && c.is_halted(), "{primary}/{fault}");
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
            assert_eq!(
                (c.core().inv_primary(), c.core().inv_hedge()),
                (p.position(), h.position())
            );
            if fault != "false_flat" {
                a.position_qty = Decimal::ZERO;
                b.position_qty = Decimal::ZERO;
                assert!(
                    c.finalize_clean_shutdown_verification(T0, (Ok(0), Ok(0)), (Ok(a), Ok(b)))
                        .is_err()
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_guard_retains_confirmed_single_and_same_sign_reductions() -> Result<()> {
    for other in [Decimal::ZERO, Decimal::new(-16, 2)] {
        let (cfg, p, h) = guard_pair()?;
        h.set_position(other);
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
        c.flatten_for_shutdown(T0).await?;
        assert_eq!(p.submitted_orders().len(), 1);
        assert_eq!(h.submitted_orders().len(), usize::from(!other.is_zero()));
        assert_eq!((p.position(), h.position()), (Decimal::ZERO, Decimal::ZERO));
        c.verify_clean_shutdown(T0 + 1).await?;
    }
    Ok(())
}

#[tokio::test]
async fn dual_prep_ok_but_hedge_book_502_or_primary_reject_or_partial_fill_never_breaks_hedge() {
    let primary = spec(VenueKind::Arcus, "AVGO-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:AVGO");

    // 1. Both preps OK, Hedge fetch_book returns 502 -> NEITHER leg dispatched, hedge intact.
    {
        let p_sim = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h_sim = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p_sim.set_book(book(T0, "390.00", "390.10"));
        h_sim.set_book(book(T0, "390.00", "390.10"));
        p_sim.set_position(Decimal::new(-20, 2));
        h_sim.set_position(Decimal::new(20, 2));
        let p = FailBookOrSubmitPort {
            inner: p_sim.clone(),
            fail_book: Arc::new(AtomicBool::new(false)),
            fail_pre_send: Arc::new(AtomicBool::new(false)),
            book_calls: Arc::new(AtomicUsize::new(0)),
        };
        let h = FailBookOrSubmitPort {
            inner: h_sim.clone(),
            fail_book: Arc::new(AtomicBool::new(true)),
            fail_pre_send: Arc::new(AtomicBool::new(false)),
            book_calls: Arc::new(AtomicUsize::new(0)),
        };
        let mut coord = PairBasisCoordinator::new(
            cfg_for("avgo_book_502", primary.clone(), hedge.clone()),
            p,
            h,
            200.0,
            20_000,
            None,
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert!(p_sim.submitted_orders().is_empty());
        assert!(h_sim.submitted_orders().is_empty());
        assert_eq!(p_sim.position() + h_sim.position(), Decimal::ZERO);
    }

    // 2. Both preps & books OK, Primary IOC Rejected (filled=0) -> Hedge MUST NOT flatten.
    {
        let p = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p.set_book(book(T0, "390.00", "390.10"));
        h.set_book(book(T0, "390.00", "390.10"));
        p.set_position(Decimal::new(-20, 2));
        h.set_position(Decimal::new(20, 2));
        p.push_outcome(SimOrderOutcome::Reject("venue_reject".to_owned()));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let mut coord = PairBasisCoordinator::new(
            cfg_for("avgo_p_rej", primary.clone(), hedge.clone()),
            p.clone(),
            h.clone(),
            200.0,
            20_000,
            None,
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert_eq!(p.position(), Decimal::new(-20, 2));
        assert_eq!(h.position(), Decimal::new(20, 2));
        assert!(h.submitted_orders().is_empty());
    }

    // 3. Both preps & books OK, Primary PartialFill (0.08 of 0.20) with asymmetric Hedge (+0.35):
    //    Hedge closes ONLY 0.23 (0.08 matching Primary fill + 0.15 excess), leaving -0.12 / +0.12.
    {
        let p = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p.set_book(book(T0, "390.00", "390.10"));
        h.set_book(book(T0, "390.00", "390.10"));
        p.set_position(Decimal::new(-20, 2));
        h.set_position(Decimal::new(35, 2));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(4, 1)));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let mut coord = PairBasisCoordinator::new(
            cfg_for("avgo_p_partial", primary.clone(), hedge.clone()),
            p.clone(),
            h.clone(),
            200.0,
            20_000,
            None,
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert_eq!(p.position(), Decimal::new(-12, 2));
        assert_eq!(h.position(), Decimal::new(12, 2));
        assert_eq!(h.submitted_orders().len(), 1);
        assert_eq!(h.submitted_orders()[0].qty, Decimal::new(23, 2));
        assert_eq!(p.position() + h.position(), Decimal::ZERO);
    }

    // 4. Journaled pre-send failure on Primary (no IntentPendingCreate written) -> Hedge preserved.
    {
        let dir = std::env::temp_dir().join(format!("pb-sd-presend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("avgo_presend.journal.jsonl");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        journal
            .write_session_start("arcus_trade_xyz", "test", "avgo_presend", JournalNs(1))
            .unwrap();
        let p_sim = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h_sim = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p_sim.set_book(book(T0, "390.00", "390.10"));
        h_sim.set_book(book(T0, "390.00", "390.10"));
        p_sim.set_position(Decimal::new(-20, 2));
        h_sim.set_position(Decimal::new(20, 2));
        let p = FailBookOrSubmitPort {
            inner: p_sim.clone(),
            fail_book: Arc::new(AtomicBool::new(false)),
            fail_pre_send: Arc::new(AtomicBool::new(true)),
            book_calls: Arc::new(AtomicUsize::new(0)),
        };
        let mut coord = PairBasisCoordinator::new(
            cfg_for("avgo_presend", primary, hedge),
            p,
            h_sim.clone(),
            200.0,
            20_000,
            Some(journal),
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert!(h_sim.submitted_orders().is_empty());
        assert_eq!(h_sim.position(), Decimal::new(20, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn unhedged_case3_reject_halts_and_substep_primary_dust_does_not_block_hedge_flatten() {
    // 1. P1-5: Unhedged single-leg (Case 3) Rejected IOC must return Err and set self.halted = true.
    {
        let primary = spec(VenueKind::Arcus, "AVGO-USD");
        let hedge = spec(VenueKind::TradeXyz, "xyz:AVGO");
        let p = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p.set_book(book(T0, "390.00", "390.10"));
        h.set_book(book(T0, "390.00", "390.10"));
        p.set_position(Decimal::new(-10, 2));
        h.set_position(Decimal::ZERO);
        p.push_outcome(SimOrderOutcome::Reject("ioc_rejected".to_owned()));
        let mut coord = PairBasisCoordinator::new(
            cfg_for("case3_rej", primary, hedge),
            p.clone(),
            h,
            200.0,
            20_000,
            None,
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert_eq!(p.position(), Decimal::new(-10, 2));
    }

    // 2. P2-6: Primary has -0.055 (step 0.01 -> fills full 0.05 leaving -0.005 unclosable dust)
    //    and Hedge has +0.05 (larger step 0.05): Hedge MUST still flatten full 0.05 instead of
    //    quantizing 0.045 down to 0 and leaving +0.045 naked exposure.
    {
        let mut primary = spec(VenueKind::Arcus, "DUST-USD");
        let mut hedge = spec(VenueKind::TradeXyz, "xyz:DUST");
        primary.step_size = Decimal::new(1, 2); // 0.01
        primary.min_order_size = Decimal::new(1, 2);
        hedge.step_size = Decimal::new(5, 2); // 0.05
        hedge.min_order_size = Decimal::new(5, 2);
        let p = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p.set_book(book(T0, "250.00", "250.10"));
        h.set_book(book(T0, "250.00", "250.10"));
        p.set_position(Decimal::new(-55, 3)); // -0.055
        h.set_position(Decimal::new(50, 3)); // +0.050
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let mut coord = PairBasisCoordinator::new(
            cfg_for("dust_step", primary, hedge),
            p.clone(),
            h.clone(),
            200.0,
            20_000,
            None,
        )
        .unwrap();
        coord.flatten_for_shutdown(T0).await.unwrap();
        assert_eq!(p.position(), Decimal::new(-5, 3));
        assert_eq!(h.position(), Decimal::ZERO);
        assert_eq!(h.submitted_orders().len(), 1);
        assert_eq!(h.submitted_orders()[0].qty, Decimal::new(50, 3));
    }
}

// Preparation adds elapsed monotonic time to T0. Let only the scripted
// backoffs advance that clock so host scheduling cannot change the first read.
#[tokio::test(start_paused = true)]
async fn shutdown_flatten_paces_local_rate_budget_but_fails_fast_on_outage_cooldown() {
    struct ScriptedBookPort {
        inner: SimVenuePort,
        err_msg: &'static str,
        fail_times: usize,
        calls: Arc<AtomicUsize>,
        seen_ts: Arc<std::sync::Mutex<Vec<u64>>>,
    }

    #[async_trait]
    impl VenuePort for ScriptedBookPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.inner.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            self.seen_ts.lock().unwrap().push(now_ms);
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_times {
                anyhow::bail!("{}", self.err_msg);
            }
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.inner.cancel_all().await
        }
    }

    // 1. Local rate-budget throttle retries cleanly, advances timestamp monotonically, and flattens both legs.
    {
        let primary = spec(VenueKind::Arcus, "AVGO-USD");
        let hedge = spec(VenueKind::TradeXyz, "xyz:AVGO");
        let p_sim = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h_sim = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p_sim.set_book(book(T0, "390.00", "390.10"));
        h_sim.set_book(book(T0, "390.00", "390.10"));
        p_sim.set_position(Decimal::new(-10, 2));
        h_sim.set_position(Decimal::new(10, 2));
        p_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_ts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let h_port = ScriptedBookPort {
            inner: h_sim.clone(),
            err_msg: "REST book fallback cooling down (rate budget)",
            fail_times: 2,
            calls: Arc::clone(&calls),
            seen_ts: Arc::clone(&seen_ts),
        };
        let mut coord = PairBasisCoordinator::new(
            cfg_for("sd_paced_ok", primary, hedge),
            p_sim.clone(),
            h_port,
            200.0,
            20_000,
            None,
        )
        .unwrap();
        coord.flatten_for_shutdown(T0).await.unwrap();
        assert!(!coord.is_halted());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let ts = seen_ts.lock().unwrap().clone();
        assert_eq!(ts.len(), 3);
        assert_eq!(ts[0], T0);
        assert!(ts[2] > ts[1] && ts[1] > ts[0]);
        assert_eq!(p_sim.position(), Decimal::ZERO);
        assert_eq!(h_sim.position(), Decimal::ZERO);
    }

    // 2. Real outage cooldown (5xx/429 backoff) MUST fail fast on attempt 1 and preserve healthy hedge.
    {
        let primary = spec(VenueKind::Arcus, "AVGO-USD");
        let hedge = spec(VenueKind::TradeXyz, "xyz:AVGO");
        let p_sim = SimVenuePort::new(primary.clone(), 100.0).unwrap();
        let h_sim = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
        p_sim.set_book(book(T0, "390.00", "390.10"));
        h_sim.set_book(book(T0, "390.00", "390.10"));
        p_sim.set_position(Decimal::new(-10, 2));
        h_sim.set_position(Decimal::new(10, 2));
        let calls = Arc::new(AtomicUsize::new(0));
        let h_port = ScriptedBookPort {
            inner: h_sim.clone(),
            err_msg: "REST book fallback cooling down (2000ms remaining)",
            fail_times: 5,
            calls: Arc::clone(&calls),
            seen_ts: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let mut coord = PairBasisCoordinator::new(
            cfg_for("sd_outage_fast", primary, hedge),
            p_sim.clone(),
            h_port,
            200.0,
            20_000,
            None,
        )
        .unwrap();
        assert!(coord.flatten_for_shutdown(T0).await.is_err());
        assert!(coord.is_halted());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(p_sim.submitted_orders().is_empty());
        assert_eq!(p_sim.position(), Decimal::new(-10, 2));
        assert_eq!(h_sim.position(), Decimal::new(10, 2));
    }
}

#[tokio::test]
async fn asymmetric_primary_partial_fill_preserves_hedge_without_spurious_zero_qty_error() {
    let primary = spec(VenueKind::Arcus, "AVGO-USD");
    let hedge = spec(VenueKind::TradeXyz, "xyz:AVGO");
    let p_sim = SimVenuePort::new(primary.clone(), 100.0).unwrap();
    let h_sim = SimVenuePort::new(hedge.clone(), 100.0).unwrap();
    p_sim.set_book(book(T0, "390.00", "390.10"));
    h_sim.set_book(book(T0, "390.00", "390.10"));
    // Primary -0.20, Hedge +0.10; Primary fills 25% (+0.05) -> Primary remains -0.15,
    // so safe_single_leg_flatten_qty(+0.10, -0.15) == 0 (Hedge must stay fully open).
    p_sim.set_position(Decimal::new(-20, 2));
    h_sim.set_position(Decimal::new(10, 2));
    p_sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(25, 2)));
    let mut coord = PairBasisCoordinator::new(
        cfg_for("sd_asym_zero_target", primary, hedge),
        p_sim.clone(),
        h_sim.clone(),
        200.0,
        20_000,
        None,
    )
    .unwrap();
    let err = coord.flatten_for_shutdown(T0).await.unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("primary shutdown flatten incomplete"),
        "unexpected error: {msg}"
    );
    assert!(
        !msg.contains("raw_qty"),
        "must not invoke quantize_step_qty(0): {msg}"
    );
    assert!(coord.is_halted());
    assert_eq!(p_sim.position(), Decimal::new(-15, 2));
    assert_eq!(h_sim.position(), Decimal::new(10, 2));
    assert!(h_sim.submitted_orders().is_empty());
}
