use super::*;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus,
};
use crate::strategy::basis_core::NormalizedLegBook;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct MockPort {
    spec: VenueMarketSpec,
    state: Arc<Mutex<(Decimal, Decimal, Decimal, f64)>>, // (bid, ask, pos, eq)
}

impl MockPort {
    fn new(venue: VenueKind, market: &str, bid: Decimal, ask: Decimal) -> Self {
        Self {
            spec: VenueMarketSpec {
                venue,
                market: market.to_owned(),
                asset_class: "equity".to_owned(),
                tier: "default".to_owned(),
                settlement_currency: None,
                maker_fee_bps: 0.30,
                taker_fee_bps: 0.90,
                maker_delay_ms: 0,
                taker_delay_ms: 0,
                step_size: Decimal::new(1, 2),
                min_order_size: Decimal::new(1, 2),
                min_order_notional_usd: 10.0,
                shm_exchange_id: None,
                shm_symbol_id: None,
            },
            state: Arc::new(Mutex::new((bid, ask, Decimal::ZERO, 100.0))),
        }
    }
}

#[async_trait]
impl VenuePort for MockPort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let (bid, ask, _, _) = *self.state.lock().unwrap();
        NormalizedLegBook::from_l1(now_ms, now_ms, bid, Decimal::TEN, ask, Decimal::TEN)
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let (_, _, pos, eq) = *self.state.lock().unwrap();
        Ok(VenueAccountState {
            equity_usd: eq,
            available_margin_usd: eq,
            position_qty: pos,
            open_orders_count: 0,
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut g = self.state.lock().unwrap();
        let px = if req.is_buy { g.1 } else { g.0 };
        g.2 += if req.is_buy { req.qty } else { -req.qty };
        Ok(VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: Some("mock-oid".to_owned()),
            status: VenueOrderStatus::Filled,
            filled_qty: req.qty,
            avg_fill_price: Some(px),
            reason: None,
        })
    }
    async fn cancel_all(&self) -> Result<usize> {
        Ok(0)
    }
}

fn base_cfg() -> PairBasisConfig {
    let p = MockPort::new(
        VenueKind::TradeXyz,
        "xyz:NVDA",
        Decimal::new(10000, 2),
        Decimal::new(10001, 2),
    );
    let h = MockPort::new(
        VenueKind::Entropy,
        "io:NVDA",
        Decimal::new(10000, 2),
        Decimal::new(10001, 2),
    );
    PairBasisConfig {
        pair_id: "base".to_owned(),
        primary: p.spec,
        hedge: h.spec,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 20.0,
        max_hold_ms: 60_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 10.0,
        orphan_unwind_slippage_bps: 20.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

#[test]
fn portfolio_config_expands_and_rejects_duplicates() {
    let cfg = PairPortfolioConfig {
        portfolio_id: "xyz_io_test".to_owned(),
        portfolio_max_notional_usd: 40.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
        base: base_cfg(),
        pairs: vec![
            PairPortfolioSlotOverride {
                pair_id: "xyz_io_nvda".to_owned(),
                primary_market: "xyz:NVDA".to_owned(),
                hedge_market: "io:NVDA".to_owned(),
                shm_symbol_id: Some(1003),
                ..Default::default()
            },
            PairPortfolioSlotOverride {
                pair_id: "xyz_io_nbis".to_owned(),
                primary_market: "xyz:NBIS".to_owned(),
                hedge_market: "io:NBIS".to_owned(),
                shm_symbol_id: Some(1019),
                entry_bp: Some(6.0),
                ..Default::default()
            },
        ],
    };
    let expanded = cfg.expand_and_validate().unwrap();
    assert_eq!(expanded.len(), 2);
    assert_eq!(expanded[1].0.entry_bp, 6.0);
    assert_eq!(expanded[1].0.primary.shm_symbol_id, Some(1019));

    let mut dup = cfg.clone();
    dup.pairs[1].pair_id = "xyz_io_nvda".to_owned();
    assert!(dup.expand_and_validate().is_err());
}

#[test]
fn heterogeneous_multi_venue_portfolio_expands_cleanly_and_blocks_overlapping_legs() {
    let mut base = base_cfg();
    base.primary.shm_exchange_id = Some(7);
    base.hedge.shm_exchange_id = Some(8);
    let cfg = PairPortfolioConfig {
        portfolio_id: "mixed_multivenue".to_owned(),
        portfolio_max_notional_usd: 60.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
        base,
        pairs: vec![
            // Slot 0: TradeXYZ <-> Entropy (same-currency USDC, no FX peg)
            PairPortfolioSlotOverride {
                pair_id: "xyz_io_nvda".to_owned(),
                primary_market: "xyz:NVDA".to_owned(),
                hedge_market: "io:NVDA".to_owned(),
                shm_symbol_id: Some(1003),
                ..Default::default()
            },
            // Slot 1: Arcus <-> TradeXYZ (USDG vs USDC -> requires FX peg; resets shm_exchange_id)
            PairPortfolioSlotOverride {
                pair_id: "arc_xyz_rklb".to_owned(),
                primary_venue: Some(VenueKind::Arcus),
                primary_market: "RKLB-USD".to_owned(),
                hedge_venue: Some(VenueKind::TradeXyz),
                hedge_market: "xyz:RKLB".to_owned(),
                primary_taker_fee_bps: Some(2.25),
                hedge_taker_fee_bps: Some(0.90),
                shm_symbol_id: Some(1012),
                ..Default::default()
            },
            // Slot 2: BULK <-> TradeXYZ (same-currency USDC)
            PairPortfolioSlotOverride {
                pair_id: "bulk_xyz_btc".to_owned(),
                primary_venue: Some(VenueKind::Bulk),
                primary_market: "BTC-USD".to_owned(),
                hedge_venue: Some(VenueKind::Hyperliquid),
                hedge_market: "BTC".to_owned(),
                primary_taker_fee_bps: Some(0.0),
                hedge_taker_fee_bps: Some(3.5),
                ..Default::default()
            },
        ],
    };
    let expanded = cfg.expand_and_validate().unwrap();
    assert_eq!(expanded.len(), 3);
    assert!(!expanded[0].1.requires_cross_stablecoin_peg);
    assert!(expanded[1].1.requires_cross_stablecoin_peg);
    assert_eq!(expanded[1].0.primary.venue, VenueKind::Arcus);
    assert_eq!(expanded[1].0.primary.shm_exchange_id, None);
    assert_eq!(expanded[1].0.hedge.venue, VenueKind::TradeXyz);
    assert_eq!(expanded[1].0.hedge.shm_exchange_id, None);
    assert!((expanded[1].0.primary.taker_fee_bps - 2.25).abs() < 1e-9);
    assert!(!expanded[2].1.requires_cross_stablecoin_peg);
    assert_eq!(expanded[2].0.primary.venue, VenueKind::Bulk);

    // Overlapping leg on TradeXyz:xyz:NVDA across two different venue pairs MUST fail closed!
    let mut overlap = cfg.clone();
    overlap.pairs[1].hedge_market = "xyz:nvda".to_owned();
    let err = overlap.expand_and_validate().unwrap_err().to_string();
    assert!(err.contains("overlapping venue/market leg"), "got: {err}");
}

#[tokio::test]
async fn portfolio_loop_enforces_shared_notional_cap_without_in_flight_deadlock() {
    let mut c0 = base_cfg();
    c0.pair_id = "slot_nvda".to_owned();
    let mut c1 = base_cfg();
    c1.pair_id = "slot_nbis".to_owned();
    c1.primary.market = "xyz:NBIS".to_owned();
    c1.hedge.market = "io:NBIS".to_owned();

    // Both slots show +20 bp edge (primary ask 100.00, hedge bid 100.20),
    // but shared portfolio_max_notional_usd = 25.0 only allows ONE $20 clip!
    let p0 = MockPort::new(
        VenueKind::TradeXyz,
        "xyz:NVDA",
        Decimal::new(9999, 2),
        Decimal::new(10000, 2),
    );
    let h0 = MockPort::new(
        VenueKind::Entropy,
        "io:NVDA",
        Decimal::new(10020, 2),
        Decimal::new(10021, 2),
    );
    let p1 = MockPort::new(
        VenueKind::TradeXyz,
        "xyz:NBIS",
        Decimal::new(9999, 2),
        Decimal::new(10000, 2),
    );
    let h1 = MockPort::new(
        VenueKind::Entropy,
        "io:NBIS",
        Decimal::new(10020, 2),
        Decimal::new(10021, 2),
    );

    let state_dir = std::env::temp_dir().join(format!(
        "alephtx_pb_portfolio_test_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 500,
        max_duration_secs: Some(1),
        ..PairBasisRunOptions::default()
    };
    let shutdown = ShutdownLatch::new();
    let p0_ctl = p0.clone();
    let h0_ctl = h0.clone();
    let p1_ctl = p1.clone();
    let h1_ctl = h1.clone();
    // Flip slot 0 back to convergence after 40ms so slot 0 exits, freeing cap for slot 1!
    let flipper = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        p0_ctl.state.lock().unwrap().0 = Decimal::new(10005, 2);
        p0_ctl.state.lock().unwrap().1 = Decimal::new(10006, 2);
        h0_ctl.state.lock().unwrap().0 = Decimal::new(10000, 2);
        h0_ctl.state.lock().unwrap().1 = Decimal::new(10001, 2);
        // Once slot 1 enters after cap frees, converge slot 1 too so shutdown is flat!
        tokio::time::sleep(Duration::from_millis(80)).await;
        p1_ctl.state.lock().unwrap().0 = Decimal::new(10005, 2);
        p1_ctl.state.lock().unwrap().1 = Decimal::new(10006, 2);
        h1_ctl.state.lock().unwrap().0 = Decimal::new(10000, 2);
        h1_ctl.state.lock().unwrap().1 = Decimal::new(10001, 2);
    });
    let report = run_guarded_portfolio_loop(
        "test_cap_portfolio",
        25.0,
        vec![(c0, p0, h0), (c1, p1, h1)],
        &opts,
        shutdown,
        |_, _, _| None,
    )
    .await
    .unwrap();
    flipper.await.unwrap();
    assert!(report.all_clean_shutdown_verified);
    assert!(report.pairs[0].metrics.executed_entries >= 1);
    assert!(report.pairs[0].metrics.executed_exits >= 1);
    // Proves slot 1 was NOT deadlocked in_flight while capped by portfolio_max_notional_usd!
    assert!(report.pairs[1].metrics.executed_entries >= 1);
    assert!(report.pairs[1].metrics.executed_exits >= 1);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn graceful_shutdown_flattens_open_hedged_positions_and_verifies_clean_restart() {
    let mut cfg = base_cfg();
    cfg.pair_id = "graceful_flat_nvda".to_owned();
    let p = MockPort::new(
        VenueKind::TradeXyz,
        "xyz:NVDA",
        Decimal::new(9999, 2),
        Decimal::new(10000, 2),
    );
    let h = MockPort::new(
        VenueKind::Entropy,
        "io:NVDA",
        Decimal::new(10020, 2),
        Decimal::new(10021, 2),
    );
    let state_dir = std::env::temp_dir().join(format!(
        "alephtx_pb_graceful_flat_{}",
        uuid::Uuid::new_v4().simple()
    ));
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 500,
        max_duration_secs: Some(5),
        ..PairBasisRunOptions::default()
    };
    let shutdown = ShutdownLatch::new();
    let shutdown_trip = shutdown.clone();
    // Trigger shutdown WHILE slot holds an open hedged position (never converges on its own!).
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(45)).await;
        shutdown_trip.trigger();
    });
    let report = run_guarded_portfolio_loop(
        "test_graceful_flat",
        40.0,
        vec![(cfg.clone(), p.clone(), h.clone())],
        &opts,
        shutdown,
        |_, _, _| None,
    )
    .await
    .unwrap();
    assert_eq!(report.stop_reason, "shutdown_signal");
    assert!(report.all_clean_shutdown_verified);
    assert!(report.pairs[0].metrics.executed_entries >= 1);
    assert_eq!(p.state.lock().unwrap().2, Decimal::ZERO);
    assert_eq!(h.state.lock().unwrap().2, Decimal::ZERO);

    // Clean restart MUST succeed immediately after graceful shutdown flatten.
    let latch2 = ShutdownLatch::new();
    latch2.trigger();
    let report2 = run_guarded_portfolio_loop(
        "test_graceful_flat",
        40.0,
        vec![(cfg, p, h)],
        &opts,
        latch2,
        |_, _, _| None,
    )
    .await
    .unwrap();
    assert!(report2.all_clean_shutdown_verified);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn multivenue_zero_lighter_example_portfolio_config_validates_all_34_disjoint_slots() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("config.pair_basis.multivenue_portfolio.example.toml");
    let raw = std::fs::read_to_string(&path).expect("read multivenue portfolio example TOML");
    let cfg: PairPortfolioConfig = toml::from_str(&raw).expect("parse multivenue portfolio TOML");
    let expanded = cfg
        .expand_and_validate()
        .expect("34-symbol heterogeneous zero-Lighter portfolio must validate cleanly");
    assert_eq!(expanded.len(), 34);
    let xyz_io_count = expanded
        .iter()
        .filter(|(c, a)| {
            c.primary.venue == VenueKind::TradeXyz
                && c.hedge.venue == VenueKind::Entropy
                && !a.requires_cross_stablecoin_peg
                && c.first_leg_override == Some(crate::runtime::venue_port::LegRole::Hedge)
        })
        .count();
    let arcus_xyz_count = expanded
        .iter()
        .filter(|(c, a)| {
            c.primary.venue == VenueKind::Arcus
                && c.hedge.venue == VenueKind::TradeXyz
                && a.requires_cross_stablecoin_peg
                && c.first_leg_override == Some(crate::runtime::venue_port::LegRole::Hedge)
        })
        .count();
    assert_eq!(xyz_io_count, 11);
    assert_eq!(arcus_xyz_count, 23);
}

#[derive(Clone)]
struct FlattenRacePort {
    port: MockPort,
    fail_book: bool,
    submitted: Arc<tokio::sync::Notify>,
    writes: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl VenuePort for FlattenRacePort {
    fn spec(&self) -> &VenueMarketSpec {
        self.port.spec()
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if self.fail_book {
            self.submitted.notified().await;
            anyhow::bail!("synthetic primary book unavailable");
        }
        self.port.fetch_book(now_ms).await
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.port.fetch_account(now_ms).await
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        assert!(req.reduce_only);
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.submitted.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        self.port.submit_order(req).await
    }

    async fn cancel_all(&self) -> Result<usize> {
        self.port.cancel_all().await
    }
}

#[tokio::test(start_paused = true)]
async fn portfolio_flatten_waits_for_in_flight_sibling_on_book_error() {
    let cfg = base_cfg();
    let submitted = Arc::new(tokio::sync::Notify::new());
    let make = |spec: &VenueMarketSpec, pos: Decimal, fail_book| {
        let port = MockPort::new(
            spec.venue,
            &spec.market,
            Decimal::from(100),
            Decimal::new(10001, 2),
        );
        port.state.lock().unwrap().2 = pos;
        FlattenRacePort {
            port,
            fail_book,
            submitted: Arc::clone(&submitted),
            writes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    };
    let primary = make(&cfg.primary, Decimal::ONE, true);
    let hedge = make(&cfg.hedge, -Decimal::ONE, false);
    let dir = std::env::temp_dir().join(format!("pair-flatten-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join(format!("{}.journal.jsonl", cfg.pair_id));
    let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
    let venue = OrderIdentityScope::portfolio("flatten_error")
        .namespace(&cfg)
        .session_venue([&primary, &hedge]);
    journal
        .write_session_start(
            venue,
            "track02_pair_basis_portfolio",
            &cfg.pair_id,
            JournalNs(1),
        )
        .unwrap();
    drop(journal);
    let before = std::fs::read(&path).unwrap();
    let opts = PairPortfolioFlattenOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_rounds: 1,
        verify_delay_ms: 0,
        ..Default::default()
    };
    let started = tokio::time::Instant::now();
    let error = run_portfolio_flatten_with_ports(
        "flatten_error",
        vec![(cfg, primary.clone(), hedge.clone())],
        &opts,
    )
    .await
    .expect_err("primary book failure blocks portfolio verification");
    assert!(format!("{error:#}").contains("synthetic primary book unavailable"));
    assert_eq!(primary.writes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(hedge.writes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(hedge.port.state.lock().unwrap().2, Decimal::ZERO);
    assert_eq!(started.elapsed().as_millis(), 30);
    assert_eq!(before, std::fs::read(&path).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn per_venue_leverage_cap_isolates_small_venue_without_blocking_other_venues() {
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::strategy::pair_basis::FxQuote;

    let mut base = base_cfg();
    base.dry_run = false;
    base.entry_bp = 5.0;
    base.exit_bp = 50.0;
    base.clip_usd = 20.0;
    base.max_notional_usd = 40.0;
    // Two $20 clips must be closable by a single protected shutdown order.
    base.max_order_usd = 50.0;
    base.max_total_notional_usd = 40.0;

    let mk_slot =
        |id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str, peq: f64, heq: f64| {
            let mut c = base.clone();
            c.pair_id = id.to_owned();
            c.primary.venue = pv;
            c.primary.market = pm.to_owned();
            c.primary.settlement_currency = Some(pv.default_settlement_currency().to_owned());
            c.hedge.venue = hv;
            c.hedge.market = hm.to_owned();
            c.hedge.settlement_currency = Some(hv.default_settlement_currency().to_owned());
            let p = SimVenuePort::new(c.primary.clone(), peq).unwrap();
            let h = SimVenuePort::new(c.hedge.clone(), heq).unwrap();
            let now = SystemClock.now_unix_ms();
            let pb = NormalizedLegBook::from_l1(
                now,
                now,
                Decimal::new(9998, 2),
                Decimal::from(50),
                Decimal::new(10000, 2),
                Decimal::from(50),
            )
            .unwrap();
            let hb = NormalizedLegBook::from_l1(
                now,
                now,
                Decimal::new(10025, 2),
                Decimal::from(50),
                Decimal::new(10027, 2),
                Decimal::from(50),
            )
            .unwrap();
            p.set_book(pb);
            h.set_book(hb);
            p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            // Shutdown flatten outcomes
            p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            (c, p, h)
        };

    // Entropy ($20 * 1.5x = $30) allows slot 0 ($20) and blocks slot 1 ($40 > $30),
    // while Arcus ($100) <-> TradeXYZ ($50 * 1.5x = $75) slot 2 STILL opens ($40 <= $75)!
    let s0 = mk_slot(
        "xyz_io_mu",
        VenueKind::TradeXyz,
        "xyz:MU",
        VenueKind::Entropy,
        "io:MU",
        50.0,
        20.0,
    );
    let s1 = mk_slot(
        "xyz_io_dram",
        VenueKind::TradeXyz,
        "xyz:DRAM",
        VenueKind::Entropy,
        "io:DRAM",
        50.0,
        20.0,
    );
    let s2 = mk_slot(
        "arc_xyz_rklb",
        VenueKind::Arcus,
        "RKLB-USD",
        VenueKind::TradeXyz,
        "xyz:RKLB",
        100.0,
        50.0,
    );

    let state_dir = std::env::temp_dir().join(format!("pb-vlev-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 60_000,
        max_duration_secs: Some(1),
    };
    let latch = ShutdownLatch::new();
    let latch_c = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        latch_c.trigger();
    });
    // One stable FX observation throughout this test, independent of how often it is read.
    let fx = FxQuote::new(1.0, 1.0, SystemClock.now_unix_ms());
    let rep = run_guarded_portfolio_loop_with_caps(
        "venue_lev_iso",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![s0, s1, s2],
        &opts,
        latch,
        |_, _, _| Some(fx),
    )
    .await
    .unwrap();
    assert!(rep.all_clean_shutdown_verified);
    assert_eq!(rep.pairs[0].metrics.executed_entries, 1);
    assert_eq!(rep.pairs[1].metrics.executed_entries, 0);
    // Slot 2 (Arcus $100 <-> TradeXYZ $50) freely fills both $20 clips ($40; TradeXYZ total $60 <= $75)!
    assert_eq!(rep.pairs[2].metrics.executed_entries, 2);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[path = "pair_basis_portfolio_reconcile_tests.rs"]
mod reconcile_tests;

#[path = "pair_basis_reliability_tests.rs"]
mod reliability;

#[path = "pair_basis_entry_tests.rs"]
mod entry_tests;

#[tokio::test]
async fn single_recovery_requires_original_track_and_both_accounts_before_cancel() -> Result<()> {
    use reliability::{TestState, simulated_port};
    let state = TestState::new();
    let cfg = base_cfg();
    let p = simulated_port(&cfg.primary, 9999)?;
    let h = simulated_port(&cfg.hedge, 10025)?;
    let path = state.0.join("base.journal.jsonl");
    let scope = OrderIdentityScope::single();
    let opts = PairPortfolioFlattenOptions {
        confirm_live_canary: true,
        reconcile_journal: true,
        state_dir: state.0.clone(),
        verify_delay_ms: 0,
        ..Default::default()
    };
    let slots = vec![(cfg.clone(), p.clone(), h.clone())];
    let recover = || flatten::run_scoped_flatten(None, slots.clone(), &opts);
    assert!(
        recover().await.is_err(),
        "single recovery needs the original journal"
    );
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        scope.namespace(&cfg).session_venue([&p, &h]),
        "track02_pair_basis",
        &cfg.pair_id,
        JournalNs(1),
    )?;
    drop(j);
    let before = std::fs::read(&path)?;
    assert!(
        run_portfolio_flatten_with_ports("base", slots.clone(), &opts)
            .await
            .is_err()
    );
    for port in [&p, &h] {
        port.set_account_scope("other");
        assert!(recover().await.is_err());
        port.set_account_scope("synthetic");
    }
    let mut changed = cfg.clone();
    changed.hedge.market = "io:OTHER".into();
    let other = simulated_port(&changed.hedge, 10025)?;
    assert!(
        flatten::run_scoped_flatten(None, vec![(changed, p.clone(), other.clone())], &opts)
            .await
            .is_err()
    );
    assert_eq!(
        p.cancel_calls() + h.cancel_calls() + other.cancel_calls(),
        0
    );
    assert_eq!(std::fs::read(&path)?, before);
    let report = recover().await?;
    assert_eq!(report.journals_reconciled, 1);
    assert_eq!(
        ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
        2
    );
    assert!(!state.0.join("base.flatten.journal.jsonl").exists());
    let committed = std::fs::read(&path)?;
    assert_eq!(recover().await?.journals_reconciled, 0);
    assert_eq!(std::fs::read(&path)?, committed);
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn single_recovery_uses_single_namespace_for_emergency_and_never_replays_unknown()
-> Result<()> {
    use crate::runtime::venue_port::{LegRole, RecoveryLookup, adapters::SimOrderOutcome};
    use reliability::{TestState, simulated_port};
    let state = TestState::new();
    let mut cfg = base_cfg();
    cfg.pair_id = " base ".into();
    let p = simulated_port(&cfg.primary, 9999)?;
    let h = simulated_port(&cfg.hedge, 10025)?;
    let ns = OrderIdentityScope::single().namespace(&cfg);
    let path = state.0.join("base.journal.jsonl");
    let mut j = ExecutionJournal::open_and_check_restart(&path)?;
    j.write_session_start(
        ns.session_venue([&p, &h]),
        "track02_pair_basis",
        &cfg.pair_id,
        JournalNs(1),
    )?;
    drop(j);
    let opts = PairPortfolioFlattenOptions {
        state_dir: state.0.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_delay_ms: 0,
        ..Default::default()
    };
    p.set_position(Decimal::new(2, 1));
    p.push_outcome(SimOrderOutcome::UncertainTimeout);
    let recover =
        || flatten::run_scoped_flatten(None, vec![(cfg.clone(), p.clone(), h.clone())], &opts);
    assert!(recover().await.is_err());
    let req = p.submitted_orders().pop().expect("one recovery IOC");
    assert!(req.reduce_only);
    assert_eq!(
        ns.recover_leg(&req.client_order_id, 1, true)?,
        LegRole::Primary
    );
    assert!(
        OrderIdentityScope::portfolio("base")
            .namespace(&cfg)
            .recover_leg(&req.client_order_id, 1, true)
            .is_err()
    );
    p.set_position(Decimal::ZERO);
    assert!(recover().await.is_err());
    let emergency = state.0.join("base.flatten.journal.jsonl");
    assert!(ExecutionJournal::check_clean_restart(&emergency).is_err());
    p.set_recovery_lookup(RecoveryLookup::Terminal(VenueOrderResult {
        client_order_id: req.client_order_id,
        exchange_order_id: None,
        status: VenueOrderStatus::Rejected,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: None,
    }));
    assert!(recover().await?.all_verified_flat);
    assert_eq!(p.submitted_orders().len(), 1);
    recovery::check_directory(&state.0, &[])?;
    Ok(())
}
