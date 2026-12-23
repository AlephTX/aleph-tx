use super::*;
use crate::strategy::pair_basis::FxQuote;
use std::sync::atomic::{AtomicUsize, Ordering};

type MockBookState = Arc<Mutex<(Decimal, Decimal, Decimal, f64)>>;

#[derive(Clone)]
struct Reconcile429Port {
    inner: MockPort,
    account_calls: Arc<AtomicUsize>,
    order_calls: Arc<AtomicUsize>,
    fail_on_call: usize,
    unlock_other: Option<MockBookState>,
    on_entry_latch: Option<ShutdownLatch>,
}

#[async_trait]
impl VenuePort for Reconcile429Port {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let call = self.account_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.fail_on_call {
            if let Some(other) = &self.unlock_other {
                let mut g = other.lock().unwrap();
                g.0 = Decimal::new(10030, 2);
                g.1 = Decimal::new(10032, 2);
            }
            anyhow::bail!("HTTP status client error (429 Too Many Requests)");
        }
        self.inner.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let res = self.inner.submit_order(req).await?;
        if !req.reduce_only && res.filled_qty > Decimal::ZERO {
            self.order_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(l) = &self.on_entry_latch {
                l.trigger();
            }
        }
        Ok(res)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
}

#[test]
fn reconcile_error_chain_preserves_429_and_avoids_pair_id_venue_cross_cooldown() {
    let wrapped = anyhow::anyhow!("HTTP status client error (429 Too Many Requests)")
        .context("failed to query hedge venue account");
    let detail = format!("{wrapped:#}");
    assert!(telemetry::looks_like_rate_limit(&detail));

    let mut tele = telemetry::PortfolioTelemetry::from_env("iso_test", 1_000);
    let bo = tele.record_pair_error("arcus", "trade_xyz", &detail, 1_000);
    assert_eq!(bo, 2_000, "wrapped 429 must trigger 2s rate-limit backoff");
    assert!(tele.venue_in_cooldown("trade_xyz", 1_500));
    assert!(
        !tele.venue_in_cooldown("arcus", 1_500),
        "hedge-only error must not cool primary venue even when pair_id starts with 'arcus_'"
    );
}

#[tokio::test]
async fn hedge_reconcile_429_on_arcus_prefixed_pair_id_does_not_cool_healthy_arcus_slots() {
    let mk_cfg = |pair_id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str| {
        let mut c = base_cfg();
        c.dry_run = false;
        c.pair_id = pair_id.to_owned();
        c.entry_bp = 5.0;
        c.exit_bp = 50.0;
        c.clip_usd = 20.0;
        c.max_notional_usd = 20.0;
        c.max_order_usd = 20.0;
        c.max_total_notional_usd = 20.0;
        c.primary.venue = pv;
        c.primary.market = pm.to_owned();
        c.primary.settlement_currency = Some(pv.default_settlement_currency().to_owned());
        c.hedge.venue = hv;
        c.hedge.market = hm.to_owned();
        c.hedge.settlement_currency = Some(hv.default_settlement_currency().to_owned());
        c
    };

    let latch = ShutdownLatch::new();
    let s0_p = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Arcus,
            "RKLB-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        order_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 0,
        unlock_other: None,
        on_entry_latch: None,
    };
    let s1_p_calls = Arc::new(AtomicUsize::new(0));
    let s1_p_orders = Arc::new(AtomicUsize::new(0));
    let s1_p = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Arcus,
            "SOL-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::clone(&s1_p_calls),
        order_calls: Arc::clone(&s1_p_orders),
        fail_on_call: 0,
        unlock_other: None,
        on_entry_latch: Some(latch.clone()),
    };
    let s1_h = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Bulk,
            "SOL-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        order_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 0,
        unlock_other: None,
        on_entry_latch: None,
    };
    // Hedge fails with 429 on 2nd account call (first periodic reconcile) and unlocks slot 1 edge.
    let s0_h_calls = Arc::new(AtomicUsize::new(0));
    let s0_h = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::TradeXyz,
            "xyz:RKLB",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::clone(&s0_h_calls),
        order_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 2,
        unlock_other: Some(Arc::clone(&s1_h.inner.state)),
        on_entry_latch: None,
    };

    let c0 = mk_cfg(
        "arcus_xyz_rklb",
        VenueKind::Arcus,
        "RKLB-USD",
        VenueKind::TradeXyz,
        "xyz:RKLB",
    );
    let c1 = mk_cfg(
        "arcus_bulk_sol",
        VenueKind::Arcus,
        "SOL-USD",
        VenueKind::Bulk,
        "SOL-USD",
    );

    let state_dir = std::env::temp_dir().join(format!("pb-rec429-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        // Exercise 20 checkpoints during the 2 s cooldown. A 15 ms test
        // interval can expire inside every intent fsync on a busy builder.
        // The delay tests separately force a checkpoint during dispatch.
        reconcile_interval_ms: 100,
        max_duration_secs: Some(6),
    };
    let mid_probe = Arc::new(Mutex::new(None::<(usize, usize, usize)>));
    let mid_probe_c = Arc::clone(&mid_probe);
    let s0_h_c = Arc::clone(&s0_h_calls);
    let s1_p_c = Arc::clone(&s1_p_calls);
    let s1_o_c = Arc::clone(&s1_p_orders);
    let probe = tokio::spawn(async move {
        // Start sampling from the injected failure, independent of startup I/O.
        while s0_h_c.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(650)).await;
        *mid_probe_c.lock().unwrap() = Some((
            s0_h_c.load(Ordering::SeqCst),
            s1_p_c.load(Ordering::SeqCst),
            s1_o_c.load(Ordering::SeqCst),
        ));
    });
    // One stable FX observation throughout this test, independent of how often it is read.
    let fx = FxQuote::new(1.0, 1.0, SystemClock.now_unix_ms());
    let s0_orders = s0_p.order_calls.clone();
    let s1_primary = s1_p.inner.state.clone();
    let s1_hedge = s1_h.inner.state.clone();
    let result = run_guarded_portfolio_loop_with_caps(
        "reconcile_429_iso",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![(c0, s0_p, s0_h), (c1, s1_p, s1_h)],
        &opts,
        latch,
        |_, _, _| Some(fx),
    )
    .await;
    assert!(probe.is_finished(), "missing mid-cooldown observation");
    probe.await.unwrap();
    let (mid_s0_h, mid_s1_p, mid_s1_orders) =
        mid_probe.lock().unwrap().expect("mid-cooldown probe");
    assert_eq!(
        mid_s0_h, 2,
        "cooled TradeXYZ hedge must NOT be retried early during 2s cooldown"
    );
    assert!(
        mid_s1_p >= 4,
        "healthy Arcus<->BULK slot must keep reconciling during TradeXYZ cooldown (got {mid_s1_p})"
    );
    assert_eq!(
        mid_s1_orders, 0,
        "new portfolio entries must remain fail-closed until unverified sibling c0 reconciles"
    );
    assert_eq!(s0_orders.load(Ordering::SeqCst), 0);
    assert!(
        s1_p_orders.load(Ordering::SeqCst) >= 1,
        "healthy Arcus<->BULK slot must enter once TradeXYZ cooldown expires and c0 verifies"
    );
    // The latch fires immediately after the healthy slot enters. BULK
    // has no automatic lookup, so stop must not break this hedge.
    let err = result.expect_err("BULK paired inventory requires explicit recovery");
    let reason = err.to_string();
    assert!(reason.contains("arcus_bulk_sol: shutdown_unverified"));
    let qty = s1_primary.lock().unwrap().2;
    assert!(qty > Decimal::ZERO);
    assert_eq!(s1_hedge.lock().unwrap().2, -qty);
    let ledger = state_dir.join("arcus_bulk_sol.journal.jsonl");
    assert!(ledger.is_file() && ExecutionJournal::check_clean_restart(&ledger).is_err());
    assert!(
        ExecutionJournal::check_clean_restart(&state_dir.join("arcus_xyz_rklb.journal.jsonl"))
            .is_ok()
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn reconcile_sweep_deduplicates_failed_shared_venue_without_skipping_healthy_venues() {
    let mk_cfg = |pair_id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str| {
        let mut c = base_cfg();
        c.pair_id = pair_id.to_owned();
        c.primary.venue = pv;
        c.primary.market = pm.to_owned();
        c.primary.settlement_currency = Some(pv.default_settlement_currency().to_owned());
        c.hedge.venue = hv;
        c.hedge.market = hm.to_owned();
        c.hedge.settlement_currency = Some(hv.default_settlement_currency().to_owned());
        c
    };
    let shared_xyz_calls = Arc::new(AtomicUsize::new(0));
    let healthy_bulk_calls = Arc::new(AtomicUsize::new(0));
    let mk_port =
        |venue: VenueKind, mkt: &str, counter: Arc<AtomicUsize>, fail_on: usize| Reconcile429Port {
            inner: MockPort::new(venue, mkt, Decimal::new(9999, 2), Decimal::new(10000, 2)),
            account_calls: counter,
            order_calls: Arc::new(AtomicUsize::new(0)),
            fail_on_call: fail_on,
            unlock_other: None,
            on_entry_latch: None,
        };
    // 3 slots share TradeXYZ (1st call fails with 429); 4th slot is healthy Arcus<->BULK.
    let mut coords = vec![
        PairBasisCoordinator::new(
            mk_cfg(
                "arcus_xyz_rklb",
                VenueKind::Arcus,
                "RKLB-USD",
                VenueKind::TradeXyz,
                "xyz:RKLB",
            ),
            mk_port(
                VenueKind::Arcus,
                "RKLB-USD",
                Arc::new(AtomicUsize::new(0)),
                0,
            ),
            mk_port(
                VenueKind::TradeXyz,
                "xyz:RKLB",
                Arc::clone(&shared_xyz_calls),
                1,
            ),
            200.0,
            20_000,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            mk_cfg(
                "xyz_io_mu",
                VenueKind::TradeXyz,
                "xyz:MU",
                VenueKind::Entropy,
                "io:MU",
            ),
            mk_port(
                VenueKind::TradeXyz,
                "xyz:MU",
                Arc::clone(&shared_xyz_calls),
                1,
            ),
            mk_port(
                VenueKind::Entropy,
                "io:MU",
                Arc::new(AtomicUsize::new(0)),
                0,
            ),
            200.0,
            20_000,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            mk_cfg(
                "arcus_xyz_nbis",
                VenueKind::Arcus,
                "NBIS-USD",
                VenueKind::TradeXyz,
                "xyz:NBIS",
            ),
            mk_port(
                VenueKind::Arcus,
                "NBIS-USD",
                Arc::new(AtomicUsize::new(0)),
                0,
            ),
            mk_port(
                VenueKind::TradeXyz,
                "xyz:NBIS",
                Arc::clone(&shared_xyz_calls),
                1,
            ),
            200.0,
            20_000,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            mk_cfg(
                "arcus_bulk_sol",
                VenueKind::Arcus,
                "SOL-USD",
                VenueKind::Bulk,
                "SOL-USD",
            ),
            mk_port(
                VenueKind::Arcus,
                "SOL-USD",
                Arc::new(AtomicUsize::new(0)),
                0,
            ),
            mk_port(
                VenueKind::Bulk,
                "SOL-USD",
                Arc::clone(&healthy_bulk_calls),
                0,
            ),
            200.0,
            20_000,
            None,
        )
        .unwrap(),
    ];
    let mut tele = telemetry::PortfolioTelemetry::from_env("sweep_dedup", 1_000);
    let (rec_err, rec_rl) = flatten::reconcile_portfolio_sweep(&mut coords, &mut tele, 2_000).await;
    assert!(rec_err.is_some());
    assert!(rec_rl);
    assert_eq!(
        shared_xyz_calls.load(Ordering::SeqCst),
        1,
        "shared TradeXYZ venue must be queried AT MOST ONCE in a sweep after 429"
    );
    assert_eq!(
        healthy_bulk_calls.load(Ordering::SeqCst),
        1,
        "unrelated healthy Arcus<->BULK slot must still be reconciled in the same sweep"
    );
    assert!(tele.venue_in_cooldown("trade_xyz", 2_500));
    assert!(!tele.venue_in_cooldown("arcus", 2_500));
    assert!(!tele.venue_in_cooldown("bulk", 2_500));
}

#[test]
fn prioritize_slot_indices_demotes_wide_spread_toxic_slots_and_applies_spread_surcharge() {
    use crate::runtime::venue_port::adapters::SimVenuePort;
    use crate::strategy::basis_core::BasisToxicityGuardConfig;

    let now = 1_700_000_000_000_u64;
    let mk_slot = |id: &str, pb: NormalizedLegBook, hb: NormalizedLegBook| {
        let mut c = base_cfg();
        c.pair_id = id.to_owned();
        c.spread_cost_entry_coeff = 0.5;
        c.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_combined_spread_bps: 20.0,
            ..Default::default()
        };
        let p = SimVenuePort::new(c.primary.clone(), 100.0).unwrap();
        let h = SimVenuePort::new(c.hedge.clone(), 100.0).unwrap();
        p.set_fast_book_max_age_ms(Some(5_000));
        h.set_fast_book_max_age_ms(Some(5_000));
        p.set_book(pb);
        h.set_book(hb);
        PairBasisCoordinator::new(c, p, h, 200.0, 20_000, None).unwrap()
    };
    let book = |b: i64, a: i64| {
        NormalizedLegBook::from_l1(
            now,
            now,
            Decimal::new(b, 2),
            Decimal::from(100),
            Decimal::new(a, 2),
            Decimal::from(100),
        )
        .unwrap()
    };
    // Slot 0: raw +15 bp, combined spread 24 bp (> 20 bp toxicity cap) -> demoted (None).
    // Slot 1: raw +11 bp, combined spread 12 bp (surcharge -6 bp -> net +1.4 bp).
    // Slot 2: raw +9 bp, combined spread 2 bp (surcharge -1 bp -> net +4.4 bp -> WINS!).
    let coords = vec![
        mk_slot("wide_toxic", book(9988, 10000), book(10015, 10027)),
        mk_slot("medium_spread", book(9994, 10000), book(10011, 10017)),
        mk_slot("tight_clean", book(9999, 10000), book(10009, 10010)),
    ];
    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, now, &mut fx),
        vec![2, 1, 0]
    );
}

#[tokio::test]
async fn reconcile_portfolio_sweep_sampled_breaks_immediately_on_confirmed_imbalance() {
    use crate::runtime::venue_port::adapters::SimVenuePort;

    let mk = |id: &str, m1: &str, m2: &str| {
        let mut c = base_cfg();
        c.pair_id = id.to_owned();
        c.primary.market = m1.to_owned();
        c.hedge.market = m2.to_owned();
        let p = SimVenuePort::new(c.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(c.hedge.clone(), 200.0).unwrap();
        let coord =
            PairBasisCoordinator::new(c, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
        (coord, p, h)
    };
    let (mut c0, p0, h0) = mk("slot0_adl", "AVGO-USD", "xyz:AVGO");
    let (c1, p1, h1) = mk("slot1_ok", "NVDA-USD", "xyz:NVDA");
    let (c2, p2, h2) = mk("slot2_ok", "TSLA-USD", "xyz:TSLA");
    // Seed balanced (-0.05 / +0.05), then inject real unplanned residual (+0.05 hedge only).
    p0.set_position(Decimal::new(-5, 2));
    h0.set_position(Decimal::new(5, 2));
    c0.reconcile_from_venues(1_000).await.unwrap();
    p0.set_position(Decimal::ZERO);
    let mut coords = vec![c0, c1, c2];
    let mut tele = telemetry::PortfolioTelemetry::from_env("adl_break", 1_000);
    let (err, rl, urgent) =
        flatten::reconcile_portfolio_sweep_sampled(&mut coords, &mut tele, || 2_000).await;
    assert!(err.is_none());
    assert!(!rl);
    assert!(urgent);
    assert_eq!(p0.account_queries(), 3); // seed + initial imbalance + uncached confirmation
    assert_eq!(p1.account_queries(), 0);
    assert_eq!(h1.account_queries(), 0);
    assert_eq!(p2.account_queries(), 0);
    assert_eq!(h2.account_queries(), 0);
}

#[tokio::test]
async fn prioritize_slot_indices_ranks_confirmed_adl_ahead_of_balanced_open_slots() {
    use crate::runtime::venue_port::adapters::SimVenuePort;
    use crate::strategy::tail_risk::AdlDeltaAction;

    let q = Decimal::new(5, 2);
    let now = 1_700_000_001_000_u64;
    for urgent in 0..4 {
        for lose_primary in [false, true] {
            let mut coords = Vec::new();
            let mut ports = Vec::new();
            for idx in 0..4 {
                let mut cfg = base_cfg();
                cfg.pair_id = format!("synthetic_slot_{idx}");
                cfg.primary.market = format!("xyz:SYNTH{idx}");
                cfg.hedge.market = format!("io:SYNTH{idx}");
                let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
                let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
                p.set_position(-q);
                h.set_position(q);
                let mut c =
                    PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None)
                        .unwrap();
                c.reconcile_from_venues(now - 1_000).await.unwrap();
                coords.push(c);
                ports.push((p, h));
            }
            if lose_primary {
                ports[urgent].0.set_position(Decimal::ZERO);
            } else {
                ports[urgent].1.set_position(Decimal::ZERO);
            }
            let mut tele = telemetry::PortfolioTelemetry::from_env("synthetic_adl_priority", 1_000);
            let (err, rate_limited, needs_urgent_tick) =
                flatten::reconcile_portfolio_sweep_sampled(&mut coords, &mut tele, || now).await;
            assert!(err.is_none() && !rate_limited && needs_urgent_tick);
            assert_eq!(
                coords[urgent].confirmed_unplanned_residual_since_ms(),
                Some(now)
            );
            let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
            let order = telemetry::prioritize_slot_indices(&coords, now, &mut fx);
            let rank = order.iter().position(|&i| i == urgent).unwrap();
            assert_eq!(
                rank, 0,
                "confirmed ADL slot {urgent} (lose_primary={lose_primary}) must rank first: {order:?}"
            );
            let rest: Vec<usize> = (0..4).filter(|&i| i != urgent).collect();
            assert_eq!(
                &order[1..],
                rest.as_slice(),
                "balanced open slots must preserve original config order after urgent slot"
            );
            let virtual_service_ms = 250 * rank as u64;
            assert!(matches!(
                coords[urgent]
                    .core()
                    .evaluate_adl_delta(now + virtual_service_ms)
                    .unwrap(),
                AdlDeltaAction::EmergencyReduceLeg { .. }
            ));

            // Prior transient step-error backoff on urgent slot must clear immediately upon
            // confirmed residual without disturbing healthy sibling backoffs.
            let mut retry_after = vec![now + 900; 4];
            clear_retry_backoff_for_confirmed_residuals(&coords, &mut retry_after);
            assert_eq!(retry_after[urgent], 0);
            for (i, &ts) in retry_after.iter().enumerate() {
                if i != urgent {
                    assert_eq!(ts, now + 900);
                }
            }
        }
    }
}

#[tokio::test]
async fn prioritize_slot_indices_orders_multiple_confirmed_residuals_by_earliest_timestamp() {
    use crate::runtime::venue_port::adapters::SimVenuePort;

    let q = Decimal::new(5, 2);
    let now = 1_700_000_005_000_u64;
    let mut coords = Vec::new();
    let mut ports = Vec::new();
    for idx in 0..4 {
        let mut cfg = base_cfg();
        cfg.pair_id = format!("multi_adl_{idx}");
        cfg.primary.market = format!("xyz:MULTI{idx}");
        cfg.hedge.market = format!("io:MULTI{idx}");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        if idx != 0 {
            p.set_position(-q);
            h.set_position(q);
        }
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
        c.reconcile_from_venues(now - 2_000).await.unwrap();
        coords.push(c);
        ports.push((p, h));
    }
    // Slot 3 confirms residual at now-100 (older/tighter SLA), slot 1 at now-20, slot 2 balanced open, slot 0 flat.
    ports[3].0.set_position(Decimal::ZERO);
    coords[3].reconcile_from_venues(now - 100).await.unwrap();
    ports[1].1.set_position(Decimal::ZERO);
    coords[1].reconcile_from_venues(now - 20).await.unwrap();

    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, now, &mut fx),
        vec![3, 1, 2, 0]
    );
}

#[derive(Clone)]
struct PendingConfirmErrorPort {
    sim: crate::runtime::venue_port::adapters::SimVenuePort,
    first_glitch: Arc<std::sync::atomic::AtomicBool>,
    fail_since: Arc<std::sync::atomic::AtomicBool>,
    glitch_qty: Decimal,
}

#[async_trait]
impl VenuePort for PendingConfirmErrorPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let mut a = self.sim.fetch_account(now_ms).await?;
        if !self.first_glitch.swap(true, Ordering::SeqCst) {
            a.position_qty = self.glitch_qty;
        }
        Ok(a)
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        ensure!(Instant::now() >= min_fresh_at);
        if self.fail_since.load(Ordering::SeqCst) {
            anyhow::bail!("HTTP status server error (500 Internal Server Error)");
        }
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
}

#[tokio::test]
async fn pending_position_confirmation_propagates_to_sibling_budget_and_clears_after_recovery() {
    use crate::runtime::venue_port::adapters::SimVenuePort;
    use std::sync::atomic::AtomicBool;

    let now = 1_700_000_010_000_u64;
    let q = Decimal::new(5, 2);
    let mut c0_cfg = base_cfg();
    c0_cfg.pair_id = "slot0_pending".to_owned();
    let p0_sim = SimVenuePort::new(c0_cfg.primary.clone(), 200.0).unwrap();
    let h0_sim = SimVenuePort::new(c0_cfg.hedge.clone(), 200.0).unwrap();
    let fail_since = Arc::new(AtomicBool::new(true));
    let p0 = PendingConfirmErrorPort {
        sim: p0_sim.clone(),
        first_glitch: Arc::new(AtomicBool::new(false)),
        fail_since: Arc::clone(&fail_since),
        glitch_qty: -q,
    };
    let c0 = PairBasisCoordinator::new(c0_cfg, p0, h0_sim, 400.0, 20_000, None).unwrap();

    let mut c1_cfg = base_cfg();
    c1_cfg.pair_id = "slot1_healthy".to_owned();
    let p1_sim = SimVenuePort::new(c1_cfg.primary.clone(), 200.0).unwrap();
    let h1_sim = SimVenuePort::new(c1_cfg.hedge.clone(), 200.0).unwrap();
    let p1 = PendingConfirmErrorPort {
        sim: p1_sim.clone(),
        first_glitch: Arc::new(AtomicBool::new(true)),
        fail_since: Arc::new(AtomicBool::new(false)),
        glitch_qty: Decimal::ZERO,
    };
    let c1 = PairBasisCoordinator::new(c1_cfg, p1, h1_sim, 400.0, 20_000, None).unwrap();

    let mut coords = vec![c0, c1];
    assert!(coords[0].reconcile_from_venues(now).await.is_err());
    assert!(coords[0].has_pending_position_confirmation());
    assert!(coords[0].confirmed_unplanned_residual_since_ms().is_none());

    // Sibling flat slot MUST observe pending_position_confirmation fail-closed in portfolio budget.
    let sib = telemetry::SiblingBudgetSnapshot::capture(
        &coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    assert!(sib.pending_position_confirmation);
    assert!(sib.valuation_window.is_none());

    // Unconfirmed pending slot MUST NOT be promoted as confirmed ADL ahead of normal priority.
    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, now, &mut fx),
        vec![0, 1]
    );

    // Authoritative recovery clears pending flag and restores sibling budget window.
    fail_since.store(false, Ordering::SeqCst);
    coords[0].reconcile_from_venues(now + 1_000).await.unwrap();
    assert!(!coords[0].has_pending_position_confirmation());
    let sib_after = telemetry::SiblingBudgetSnapshot::capture(
        &coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    assert!(!sib_after.pending_position_confirmation);
    assert_eq!(sib_after.valuation_window, Some((0, u64::MAX)));
}
