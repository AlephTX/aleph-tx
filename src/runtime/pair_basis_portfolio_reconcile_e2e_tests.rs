use super::{T0, l1_book, mk_pair_cfg, mk_slot};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::{
    PortfolioRiskCaps, reconcile, run_guarded_portfolio_loop_with_caps, telemetry,
};
use crate::runtime::pair_basis_runner::{PairBasisRunOptions, run_guarded_pair_loop_with_clock};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{HookedPort, SimPortDelegate};
use crate::strategy::pair_basis::{FxQuote, PairBasisCoordinator, PairStepOutcome};
use aleph_domain::{Clock, JournalNs, SystemClock, VirtualClock};
use aleph_exec::journal::ExecutionJournal;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
struct LiveCountdownPortInner {
    sim: SimVenuePort,
    reads: Arc<AtomicUsize>,
    read_times: Arc<Mutex<Vec<Instant>>>,
    fail_on_read: usize,
    on_fail: Option<(SimVenuePort, SimVenuePort, Arc<AtomicUsize>)>,
    flat_latch: Option<ShutdownLatch>,
}

type LiveCountdownPort = HookedPort<LiveCountdownPortInner>;

#[async_trait]
impl SimPortDelegate for LiveCountdownPortInner {
    fn sim(&self) -> &SimVenuePort {
        &self.sim
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let mut b = self.sim.fetch_book(now_ms).await?;
        b.source_ms = now_ms;
        b.receipt_ms = now_ms;
        Ok(b)
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.read_times.lock().unwrap().push(Instant::now());
        let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.fail_on_read {
            if let Some((ref track_p, ref drop_h, ref adds_snap)) = self.on_fail {
                drop_h.set_position(Decimal::ZERO);
                let adds = track_p
                    .submitted_orders()
                    .iter()
                    .filter(|o| !o.reduce_only)
                    .count();
                adds_snap.store(adds, Ordering::SeqCst);
            }
            anyhow::bail!("trade_xyz primary HTTP 429 rate limit");
        }
        self.sim.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let res = self.sim.submit_order(req).await?;
        if req.reduce_only
            && res.filled_qty > Decimal::ZERO
            && self.sim.position().is_zero()
            && let Some(ref l) = self.flat_latch
        {
            l.trigger();
        }
        Ok(res)
    }
}

fn mk_live(
    sim: SimVenuePort,
    fail_on_read: usize,
    on_fail: Option<(SimVenuePort, SimVenuePort, Arc<AtomicUsize>)>,
    flat_latch: Option<ShutdownLatch>,
) -> LiveCountdownPort {
    HookedPort(LiveCountdownPortInner {
        sim,
        reads: Arc::new(AtomicUsize::new(0)),
        read_times: Arc::new(Mutex::new(Vec::new())),
        fail_on_read,
        on_fail,
        flat_latch,
    })
}

async fn run_single_pair_429_recovery(interval_ms: u64) {
    let cfg_s = mk_pair_cfg(
        &format!("S_e2e_{interval_ms}"),
        VenueKind::TradeXyz,
        "xyz:SE2E",
        VenueKind::Entropy,
        "io:SE2E",
    );
    let sp_sim = SimVenuePort::new(cfg_s.primary.clone(), 200.0).unwrap();
    let sh_sim = SimVenuePort::new(cfg_s.hedge.clone(), 200.0).unwrap();
    let clk = VirtualClock::new(T0);
    sp_sim.set_book(l1_book(T0, 9_998, 10_000));
    sh_sim.set_book(l1_book(T0, 10_020, 10_022));
    let s_latch = ShutdownLatch::new();
    let s_adds_at_429 = Arc::new(AtomicUsize::new(0));
    let sp_port = mk_live(
        sp_sim.clone(),
        2,
        Some((sp_sim.clone(), sh_sim.clone(), Arc::clone(&s_adds_at_429))),
        Some(s_latch.clone()),
    );
    let s_dir = std::env::temp_dir().join(format!("r95a-single-{}", uuid::Uuid::new_v4()));
    let s_opts = PairBasisRunOptions {
        env_files: vec![],
        state_dir: s_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 10,
        reconcile_interval_ms: interval_ms,
        max_duration_secs: Some(8),
    };
    let s_rep = run_guarded_pair_loop_with_clock(
        cfg_s,
        sp_port.clone(),
        mk_live(sh_sim.clone(), 0, None, None),
        &s_opts,
        s_latch,
        &clk,
        |ts| Some(FxQuote::new(1.0, 1.0, ts)),
    )
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(&s_dir);
    assert!(s_rep.clean_shutdown_verified, "{s_rep:?}");
    assert_eq!(
        (sp_sim.position(), sh_sim.position()),
        (Decimal::ZERO, Decimal::ZERO)
    );
    let times = sp_port.read_times.lock().unwrap();
    assert!(
        times.len() >= 3,
        "interval={interval_ms}: expected >=3 account reads, got {}",
        times.len()
    );
    let gap_ms = times[2].duration_since(times[1]).as_millis();
    assert!(
        gap_ms >= 1_950,
        "single-pair interval={interval_ms} must respect 2s 429 retry floor, got {gap_ms} ms"
    );
    let s_before = s_adds_at_429.load(Ordering::SeqCst);
    let s_total = sp_sim
        .submitted_orders()
        .iter()
        .filter(|o| !o.reduce_only)
        .count();
    let s_reds = sp_sim
        .submitted_orders()
        .iter()
        .filter(|o| o.reduce_only)
        .count();
    assert!(
        s_before >= 1 && s_total == s_before,
        "single-pair interval={interval_ms} added orders after 429: before={s_before} total={s_total}"
    );
    assert!(
        s_reds >= 1,
        "single-pair interval={interval_ms} must emergency-reduce its naked leg"
    );
}

#[tokio::test]
async fn r95a_portfolio_and_single_pair_loops_recover_after_reconcile_error_with_zero_adds() {
    // Run portfolio (80ms) + single-pair (80ms and 2500ms) concurrently so full 2s 429 cooldown
    // enforcement is verified end-to-end without inflating wall-clock test latency.
    let portfolio_fut = async {
        let cfg_a = mk_pair_cfg(
            "A_e2e",
            VenueKind::TradeXyz,
            "xyz:AE2E",
            VenueKind::Entropy,
            "io:AE2E",
        );
        let cfg_b = mk_pair_cfg(
            "B_e2e",
            VenueKind::TradeXyz,
            "xyz:BE2E",
            VenueKind::Entropy,
            "io:BE2E",
        );
        let ap_sim = SimVenuePort::new(cfg_a.primary.clone(), 200.0).unwrap();
        let ah_sim = SimVenuePort::new(cfg_a.hedge.clone(), 200.0).unwrap();
        let bp_sim = SimVenuePort::new(cfg_b.primary.clone(), 200.0).unwrap();
        let bh_sim = SimVenuePort::new(cfg_b.hedge.clone(), 200.0).unwrap();
        let now = SystemClock.now_unix_ms();
        ap_sim.set_book(l1_book(now, 10_000, 10_002));
        ah_sim.set_book(l1_book(now, 10_000, 10_002));
        bp_sim.set_book(l1_book(now, 9_998, 10_000));
        bh_sim.set_book(l1_book(now, 10_020, 10_022));
        let latch = ShutdownLatch::new();
        let b_adds_at_429 = Arc::new(AtomicUsize::new(0));
        let ap_port = mk_live(
            ap_sim,
            2,
            Some((bp_sim.clone(), bh_sim.clone(), Arc::clone(&b_adds_at_429))),
            None,
        );
        let dir = std::env::temp_dir().join(format!("r95a-e2e-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            env_files: vec![],
            state_dir: dir.clone(),
            confirm_live_canary: true,
            poll_ms: 10,
            reconcile_interval_ms: 80,
            max_duration_secs: Some(8),
        };
        let report = run_guarded_portfolio_loop_with_caps(
            "r95a_e2e_portfolio",
            PortfolioRiskCaps {
                portfolio_max_notional_usd: 200.0,
                max_venue_margin_util: 0.95,
                max_venue_leverage: 10.0,
            },
            vec![
                (cfg_a, ap_port.clone(), mk_live(ah_sim, 0, None, None)),
                (
                    cfg_b,
                    mk_live(bp_sim.clone(), 0, None, Some(latch.clone())),
                    mk_live(bh_sim.clone(), 0, None, None),
                ),
            ],
            &opts,
            latch,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(report.all_clean_shutdown_verified, "{report:?}");
        assert_eq!(
            (bp_sim.position(), bh_sim.position()),
            (Decimal::ZERO, Decimal::ZERO)
        );
        let times = ap_port.read_times.lock().unwrap();
        assert!(times.len() >= 3);
        let gap_ms = times[2].duration_since(times[1]).as_millis();
        assert!(
            gap_ms >= 1_950,
            "portfolio 80ms interval must respect 2s 429 cooldown before retry, got {gap_ms} ms"
        );
        let b_adds_before = b_adds_at_429.load(Ordering::SeqCst);
        let b_adds_total = bp_sim
            .submitted_orders()
            .iter()
            .filter(|o| !o.reduce_only)
            .count();
        let b_reds = bp_sim
            .submitted_orders()
            .iter()
            .filter(|o| o.reduce_only)
            .count();
        assert!(
            b_adds_before >= 1 && b_adds_total == b_adds_before,
            "B added orders after 429: before={b_adds_before} total={b_adds_total}"
        );
        assert!(b_reds >= 1, "B must emergency-reduce its naked leg");
    };
    tokio::join!(
        portfolio_fut,
        run_single_pair_429_recovery(80),
        run_single_pair_429_recovery(2_500),
    );
}

#[tokio::test]
async fn r9ab_short_interval_full_sweeps_respect_cooldown_persist_429_and_preserve_200ms_residual()
{
    // 1. Short (80ms) and default (30s) intervals across multiple normal expirations and
    //    persistent 429 (2s -> 4s backoff): cooled venue is NEVER retried early while independent
    //    healthy venue continues normal full sweeps; halts only after 3 post-cooldown failures.
    for interval in [80_u64, 30_000] {
        let (a, _, _, ap) = mk_slot(
            "A",
            VenueKind::TradeXyz,
            "xyz:A",
            VenueKind::Entropy,
            "io:A",
        );
        let (b, bp, _, _) = mk_slot("B", VenueKind::Arcus, "B-USD", VenueKind::Bulk, "B-USD");
        let mut coords = vec![a, b];
        let mut tele = telemetry::PortfolioTelemetry::from_env("r9ab-horizon", T0);
        for c in &mut coords {
            let (pa, ha) = c.reconcile_from_venues(T0).await.unwrap();
            tele.record_venue_account(c.config().primary.venue.as_str(), &pa);
            tele.record_venue_account(c.config().hedge.venue.as_str(), &ha);
        }
        *ap.fail_msg.lock().unwrap() = Some("trade_xyz primary HTTP 429 rate limit".to_owned());
        let mut sweep = reconcile::ReconcileSweepState::default();
        let mut daily_loss = DailyLossGuard::open(None, 0.05, 800.0, utc_day_from_ms(T0)).unwrap();
        let mut retry_after = vec![0_u64; 2];
        let mut last = Instant::now() - Duration::from_millis(interval + 1);
        let (mut consec, mut extra) = (0_u32, 0_u64);

        // Initial 429 at T0 + 100 arms 2s cooldown on trade_xyz until T0 + 2100.
        reconcile::run_reconcile_if_due(
            "r9ab-horizon",
            &mut sweep,
            &mut coords,
            &mut tele,
            &mut daily_loss,
            &mut retry_after,
            &mut last,
            interval,
            &mut consec,
            &mut extra,
            3,
            || T0 + 100,
            || false,
        )
        .await
        .unwrap();
        assert_eq!(consec, 1);
        assert_eq!(bp.account_queries(), 2);
        assert!(coords[0].has_pending_position_confirmation());
        assert!(!coords[1].has_pending_position_confirmation());

        // Multiple scheduled expirations inside the 2s cooldown: 0 retries on trade_xyz,
        // consec stays 1 (no early halt), healthy Arcus/Bulk keeps full-sweeping when interval=80.
        let since_after_1 = ap.since_calls.load(Ordering::SeqCst);
        let healthy_before = bp.account_queries();
        for delta in [200_u64, 300, 1_500, 2_099] {
            last = Instant::now() - Duration::from_millis(100);
            reconcile::run_reconcile_if_due(
                "r9ab-horizon",
                &mut sweep,
                &mut coords,
                &mut tele,
                &mut daily_loss,
                &mut retry_after,
                &mut last,
                interval,
                &mut consec,
                &mut extra,
                3,
                || T0 + delta,
                || false,
            )
            .await
            .unwrap();
            assert_eq!(ap.since_calls.load(Ordering::SeqCst), since_after_1);
            assert_eq!(consec, 1);
            assert!(coords[0].has_pending_position_confirmation());
        }
        if interval == 80 {
            assert_eq!(bp.account_queries(), healthy_before + 4);
        } else {
            assert_eq!(bp.account_queries(), healthy_before);
        }

        // First cooldown expires at T0 + 2100: 2nd 429 arms 4s cooldown until T0 + 6100.
        last = Instant::now() - Duration::from_millis(100);
        reconcile::run_reconcile_if_due(
            "r9ab-horizon",
            &mut sweep,
            &mut coords,
            &mut tele,
            &mut daily_loss,
            &mut retry_after,
            &mut last,
            interval,
            &mut consec,
            &mut extra,
            3,
            || T0 + 2_100,
            || false,
        )
        .await
        .unwrap();
        assert_eq!(consec, 2);
        let since_after_2 = ap.since_calls.load(Ordering::SeqCst);
        assert_eq!(since_after_2, since_after_1 + 1);

        // Inside the 4s cooldown (T0 + 2200..6099): still 0 early retries on trade_xyz.
        for delta in [2_200_u64, 4_000, 6_099] {
            last = Instant::now() - Duration::from_millis(100);
            reconcile::run_reconcile_if_due(
                "r9ab-horizon",
                &mut sweep,
                &mut coords,
                &mut tele,
                &mut daily_loss,
                &mut retry_after,
                &mut last,
                interval,
                &mut consec,
                &mut extra,
                3,
                || T0 + delta,
                || false,
            )
            .await
            .unwrap();
            assert_eq!(ap.since_calls.load(Ordering::SeqCst), since_after_2);
            assert_eq!(consec, 2);
        }

        // Second cooldown expires at T0 + 6100: 3rd persistent 429 halts cleanly at limit=3.
        last = Instant::now() - Duration::from_millis(100);
        let halt = reconcile::run_reconcile_if_due(
            "r9ab-horizon",
            &mut sweep,
            &mut coords,
            &mut tele,
            &mut daily_loss,
            &mut retry_after,
            &mut last,
            interval,
            &mut consec,
            &mut extra,
            3,
            || T0 + 6_100,
            || false,
        )
        .await
        .unwrap_err();
        assert!(halt.starts_with("reconcile_halt:"), "{halt}");
        assert_eq!(consec, 3);
    }

    // 2. Confirmed unplanned residual on cooled venue keeps 200ms ADL fast path across short full
    //    sweeps, and a tick-error cooldown causes full sweep to mark the skipped slot pending and
    //    recover immediately when cooldown expires.
    let (a, ap_sim, ah_sim, ap_port) = mk_slot(
        "A_res",
        VenueKind::TradeXyz,
        "xyz:AR",
        VenueKind::Entropy,
        "io:AR",
    );
    let (b, bp_sim, bh_sim, _) = mk_slot(
        "B_res",
        VenueKind::TradeXyz,
        "xyz:BR",
        VenueKind::Entropy,
        "io:BR",
    );
    let (c, cp_sim, _, _) = mk_slot(
        "C_ok",
        VenueKind::Arcus,
        "CR-USD",
        VenueKind::Bulk,
        "CR-USD",
    );
    let qty = Decimal::new(2, 1);
    bp_sim.set_position(qty);
    bh_sim.set_position(-qty);
    let mut coords = vec![a, b, c];
    let mut tele = telemetry::PortfolioTelemetry::from_env("r9ab-200ms", T0);
    for slot in &mut coords {
        let (pa, ha) = slot.reconcile_from_venues(T0).await.unwrap();
        tele.record_venue_account(slot.config().primary.venue.as_str(), &pa);
        tele.record_venue_account(slot.config().hedge.venue.as_str(), &ha);
    }
    bh_sim.set_position(Decimal::ZERO);
    coords[1].reconcile_from_venues(T0 + 50).await.unwrap();
    assert_eq!(
        coords[1].confirmed_unplanned_residual_since_ms(),
        Some(T0 + 50)
    );

    // Tick-originated 429 cools trade_xyz until T0 + 2080; short full sweep at T0 + 100 skips A/B,
    // marks them pending, reconciles healthy C, preserves B's confirmed residual timestamp & Tier 2
    // priority, and lets B execute EmergencyReduceLeg immediately inside 200ms SLA.
    let _ = tele.record_pair_error(
        "trade_xyz",
        "entropy",
        "trade_xyz primary HTTP 429 rate limit",
        T0 + 80,
    );
    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 800.0, utc_day_from_ms(T0)).unwrap();
    let mut retry_after = vec![0_u64; 3];
    let mut last = Instant::now() - Duration::from_millis(100);
    let (mut consec, mut extra) = (0_u32, 0_u64);
    let c_before = cp_sim.account_queries();
    let b_before = bp_sim.account_queries();
    reconcile::run_reconcile_if_due(
        "r9ab-200ms",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last,
        80,
        &mut consec,
        &mut extra,
        3,
        || T0 + 100,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(consec, 0);
    assert_eq!(ap_port.since_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bp_sim.account_queries(), b_before);
    assert_eq!(cp_sim.account_queries(), c_before + 1);
    assert!(
        coords[0].has_pending_position_confirmation()
            && coords[1].has_pending_position_confirmation()
    );
    assert_eq!(
        coords[1].confirmed_unplanned_residual_since_ms(),
        Some(T0 + 50)
    );
    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    assert_eq!(
        telemetry::prioritize_slot_indices(&coords, T0 + 120, &mut fx)[0],
        1
    );
    for port in [&ap_sim, &ah_sim, &bp_sim, &bh_sim] {
        port.set_book(l1_book(T0 + 120, 10_000, 10_002));
    }
    let out = coords[1]
        .step_live_with_valuation(&VirtualClock::new(T0 + 120), &mut fx, |_, _| {
            Some("pending_position_confirmation")
        })
        .await
        .unwrap();
    assert!(matches!(out, PairStepOutcome::SingleLegReduced { filled, .. } if filled == qty));
    assert_eq!(bp_sim.position() + bh_sim.position(), Decimal::ZERO);

    // Once cooldown expires at T0 + 2080, pending recovery clears A & B immediately.
    last = Instant::now();
    let rec = reconcile::run_reconcile_if_due(
        "r9ab-200ms",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last,
        30_000,
        &mut consec,
        &mut extra,
        3,
        || T0 + 2_080,
        || false,
    )
    .await
    .unwrap();
    assert!(rec.resumed_clean_completion);
    assert!(
        !coords.iter().any(
            crate::strategy::pair_basis::PairBasisCoordinator::has_pending_position_confirmation
        )
    );
    assert_eq!(cp_sim.account_queries(), c_before + 1);
}

#[tokio::test]
async fn r563_clean_shutdown_syncs_authoritative_flat_core_and_guards_unverified_and_dry_run() {
    let qty = Decimal::new(1, 1);
    let fx_one = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

    // 1. Portfolio coalesced shutdown (no journal): halted slot externally flattened -> clean
    // report MUST report authoritative zero instead of stale core inventory.
    {
        let mut coords = Vec::new();
        let (mut p_halted, mut h_halted) = (None, None);
        for i in 0..3 {
            let pid = format!("r563_flat_{i}");
            let cfg = mk_pair_cfg(
                &pid,
                VenueKind::Arcus,
                &format!("S{i}-USD"),
                VenueKind::TradeXyz,
                &format!("xyz:S{i}"),
            );
            let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
            let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                400.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            if i == 1 {
                p.set_position(qty);
                p.set_book(l1_book(T0 + 25_000, 10_000, 10_002));
                h.set_book(l1_book(T0 + 25_000, 10_000, 10_002));
                p.push_outcome(SimOrderOutcome::UncertainTimeout);
                c.reconcile_from_venues(T0 + 24_900).await.unwrap();
                let _ = c
                    .step_live(&VirtualClock::new(T0 + 25_000), fx_one, |_| None)
                    .await
                    .unwrap();
                assert!(c.is_halted() && c.core().inv_primary() == qty);
                // External operator flattens primary before shutdown account verification.
                p.set_position(Decimal::ZERO);
                p_halted = Some(p);
                h_halted = Some(h);
            }
            coords.push(c);
        }
        let (reports, errs) =
            reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 30_000).await;
        assert!(errs.is_empty(), "{errs:?}");
        assert!(reports.iter().all(|r| r.clean_shutdown_verified));
        assert_eq!(reports[1].final_primary_position, "0");
        assert_eq!(reports[1].final_hedge_position, "0");
        assert!(coords[1].core().inv_primary().is_zero());
        assert!(p_halted.unwrap().position().is_zero() && h_halted.unwrap().position().is_zero());
    }

    // 2. Journal-backed halted slot with ZERO unresolved intents -> CleanShutdown appended and
    // core reconciled to zero; journal reopens cleanly.
    {
        let dir = std::env::temp_dir().join(format!("pb-r563-clean-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("journal.jsonl");
        let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        j.write_session_start(
            "pair_basis",
            "track02",
            "r563_clean",
            JournalNs(T0 * 1_000_000),
        )
        .unwrap();
        let cfg = mk_pair_cfg(
            "r563_jclean",
            VenueKind::Arcus,
            "JC-USD",
            VenueKind::TradeXyz,
            "xyz:JC",
        );
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        p.set_position(qty);
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h, 400.0, utc_day_from_ms(T0), Some(j))
                .unwrap();
        c.reconcile_from_venues(T0 + 100).await.unwrap();
        assert_eq!(c.core().inv_primary(), qty);
        // Simulate external flatten with no unresolved journal intent.
        p.set_position(Decimal::ZERO);
        c.verify_clean_shutdown(T0 + 200).await.unwrap();
        assert!(c.core().inv_primary().is_zero() && c.core().inv_hedge().is_zero());
        drop(c);
        assert!(ExecutionJournal::open_and_check_restart(&jpath).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3. Journal-backed halted slot WITH unresolved intent -> fail-closed ShutdownUnverified,
    // restart blocked, and stale core inventory MUST NOT be zeroed.
    {
        let dir = std::env::temp_dir().join(format!("pb-r563-unres-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("journal.jsonl");
        let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        j.write_session_start(
            "pair_basis",
            "track02",
            "r563_unres",
            JournalNs(T0 * 1_000_000),
        )
        .unwrap();
        let cfg = mk_pair_cfg(
            "r563_junres",
            VenueKind::Arcus,
            "JU-USD",
            VenueKind::TradeXyz,
            "xyz:JU",
        );
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        p.set_position(qty);
        p.set_book(l1_book(T0 + 25_000, 10_000, 10_002));
        h.set_book(l1_book(T0 + 25_000, 10_000, 10_002));
        p.push_outcome(SimOrderOutcome::UncertainTimeout);
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h, 400.0, utc_day_from_ms(T0), Some(j))
                .unwrap();
        c.reconcile_from_venues(T0 + 24_900).await.unwrap();
        let _ = c
            .step_live(&VirtualClock::new(T0 + 25_000), fx_one, |_| None)
            .await
            .unwrap();
        assert!(c.is_halted() && c.core().inv_primary() == qty);
        // Even if venue reports flat, unresolved journal intent MUST block CleanShutdown and keep core.
        p.set_position(Decimal::ZERO);
        let err = c.verify_clean_shutdown(T0 + 30_000).await.unwrap_err();
        assert!(
            err.to_string().contains("unresolved_journal_intents:1"),
            "{err}"
        );
        assert_eq!(c.core().inv_primary(), qty);
        drop(c);
        let reopen_err = ExecutionJournal::open_and_check_restart(&jpath)
            .expect_err("unresolved shutdown must block restart");
        let reopen_msg = format!("{reopen_err:#}");
        assert!(
            reopen_msg.contains("unresolved") || reopen_msg.contains("ShutdownUnverified"),
            "{reopen_msg}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 4. dry_run=true does not mutate core inventory on clean shutdown verification.
    {
        let mut cfg = mk_pair_cfg(
            "r563_dry",
            VenueKind::Arcus,
            "DR-USD",
            VenueKind::TradeXyz,
            "xyz:DR",
        );
        cfg.dry_run = true;
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        p.set_position(qty);
        h.set_position(-qty);
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, utc_day_from_ms(T0), None)
                .unwrap();
        c.reconcile_from_venues(T0 + 100).await.unwrap();
        assert_eq!((c.core().inv_primary(), c.core().inv_hedge()), (qty, -qty));
        p.set_position(Decimal::ZERO);
        h.set_position(Decimal::ZERO);
        c.verify_clean_shutdown(T0 + 200).await.unwrap();
        assert_eq!((c.core().inv_primary(), c.core().inv_hedge()), (qty, -qty));
    }
}
