use super::{T0, l1_book, mk_pair_cfg};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::{
    PortfolioRiskCaps, run_guarded_portfolio_loop_with_caps,
};
use crate::runtime::pair_basis_runner::{PairBasisRunOptions, run_guarded_pair_loop_with_clock};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::FxQuote;
use aleph_domain::{Clock, SystemClock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct LiveCountdownPort {
    sim: SimVenuePort,
    reads: Arc<AtomicUsize>,
    fail_on_read: usize,
    on_fail: Option<(SimVenuePort, SimVenuePort, Arc<AtomicUsize>)>,
    flat_latch: Option<ShutdownLatch>,
}

#[async_trait]
impl VenuePort for LiveCountdownPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let mut b = self.sim.fetch_book(now_ms).await?;
        b.source_ms = now_ms;
        b.receipt_ms = now_ms;
        Ok(b)
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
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
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
}

fn mk_live(
    sim: SimVenuePort,
    fail_on_read: usize,
    on_fail: Option<(SimVenuePort, SimVenuePort, Arc<AtomicUsize>)>,
    flat_latch: Option<ShutdownLatch>,
) -> LiveCountdownPort {
    LiveCountdownPort {
        sim,
        reads: Arc::new(AtomicUsize::new(0)),
        fail_on_read,
        on_fail,
        flat_latch,
    }
}

#[tokio::test]
async fn r95a_portfolio_and_single_pair_loops_recover_after_reconcile_error_with_zero_adds() {
    // 1. Portfolio loop: B enters before first reconcile; read #2 drops B hedge & 429s A;
    //    B MUST place 0 new entries after 429, recover via advance_pending, and flatten cleanly.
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
    let dir = std::env::temp_dir().join(format!("r95a-e2e-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        env_files: vec![],
        state_dir: dir.clone(),
        confirm_live_canary: true,
        poll_ms: 10,
        reconcile_interval_ms: 80,
        max_duration_secs: Some(6),
    };
    let report = run_guarded_portfolio_loop_with_caps(
        "r95a_e2e_portfolio",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 200.0,
            max_venue_margin_util: 0.95,
            max_venue_leverage: 10.0,
        },
        vec![
            (
                cfg_a,
                mk_live(
                    ap_sim,
                    2,
                    Some((bp_sim.clone(), bh_sim.clone(), Arc::clone(&b_adds_at_429))),
                    None,
                ),
                mk_live(ah_sim, 0, None, None),
            ),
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

    // 2. Single-pair runner: transient reconcile failure retries after backoff and flattens with 0 adds.
    let cfg_s = mk_pair_cfg(
        "S_e2e",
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
    let s_dir = std::env::temp_dir().join(format!("r95a-single-{}", uuid::Uuid::new_v4()));
    let s_opts = PairBasisRunOptions {
        env_files: vec![],
        state_dir: s_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 10,
        reconcile_interval_ms: 80,
        max_duration_secs: Some(5),
    };
    let s_rep = run_guarded_pair_loop_with_clock(
        cfg_s,
        mk_live(
            sp_sim.clone(),
            2,
            Some((sp_sim.clone(), sh_sim.clone(), Arc::clone(&s_adds_at_429))),
            Some(s_latch.clone()),
        ),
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
        "single-pair added orders after 429: before={s_before} total={s_total}"
    );
    assert!(
        s_reds >= 1,
        "single-pair must emergency-reduce its naked leg"
    );
}
