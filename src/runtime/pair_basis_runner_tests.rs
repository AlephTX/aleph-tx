use super::*;
use crate::runtime::app_harness::ProcessLockGuard;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use rust_decimal::Decimal;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_state_dir(label: &str) -> PathBuf {
    let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "aleph_pair_basis_runner_{label}_{}_{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn bulk_xyz_config(dry_run: bool) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: "bulk_xyz_mu_test".to_owned(),
        primary: VenueMarketSpec {
            venue: VenueKind::Bulk,
            market: "MU-USD".to_owned(),
            asset_class: "equity".to_owned(),
            tier: "tier_0".to_owned(),
            settlement_currency: Some("USDC".to_owned()),
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.50,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 3),
            min_order_size: Decimal::new(1, 3),
            min_order_notional_usd: 5.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        },
        hedge: VenueMarketSpec {
            venue: VenueKind::TradeXyz,
            market: "xyz:MU".to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth_mode".to_owned(),
            settlement_currency: Some("USDC".to_owned()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 3),
            min_order_size: Decimal::new(1, 3),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        },
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 28_800_000,
        max_book_age_ms: 30_000,
        max_venue_clock_skew_ms: 30_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run,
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

fn fresh_book(bid: i64, ask: i64) -> NormalizedLegBook {
    let now = now_unix_ms();
    NormalizedLegBook::from_l1(
        now,
        now,
        Decimal::new(bid, 2),
        Decimal::new(10, 0),
        Decimal::new(ask, 2),
        Decimal::new(10, 0),
    )
    .expect("book")
}

#[tokio::test]
async fn refuses_live_mode_without_explicit_confirm_flag() {
    let dir = temp_state_dir("no_confirm");
    let cfg = bulk_xyz_config(false);
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p");
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h");
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: false,
        poll_ms: 5,
        max_duration_secs: Some(1),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(cfg, p, h, &opts, ShutdownLatch::new(), |_| None)
        .await
        .expect_err("must reject live mode without confirm");
    assert!(err.to_string().contains("--confirm-live-canary"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn substep_position_blocks_single_startup() -> Result<()> {
    let dir = temp_state_dir("substep");
    let cfg = bulk_xyz_config(true);
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0)?;
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0)?;
    h.set_position(-cfg.primary.step_size.min(cfg.hedge.step_size) / Decimal::TEN);
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        max_duration_secs: Some(1),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(cfg, p, h, &opts, ShutdownLatch::new(), |_| None)
        .await
        .expect_err("a residual smaller than a lot must block startup");
    assert!(err.to_string().contains("non-flat startup"));
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn refuses_non_flat_startup_and_leaves_journal_clean() {
    let dir = temp_state_dir("non_flat");
    let cfg = bulk_xyz_config(true);
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p");
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h");
    p.set_book(fresh_book(75000, 75010));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let _ = p
        .submit_order(&crate::runtime::venue_port::VenueOrderReq {
            client_order_id: "seed".to_owned(),
            is_buy: true,
            qty: Decimal::new(1, 1),
            limit_price: Decimal::new(75100, 2),
            tif: crate::runtime::venue_port::OrderTimeInForce::Ioc,
            reduce_only: false,
        })
        .await
        .expect("seed pos");
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        poll_ms: 5,
        max_duration_secs: Some(1),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(cfg, p, h, &opts, ShutdownLatch::new(), |_| None)
        .await
        .expect_err("must refuse non-flat startup");
    assert!(err.to_string().contains("non-flat startup"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn daily_loss_rejection_persists_without_opening_a_session_or_dispatching() -> Result<()> {
    let dir = temp_state_dir("loss_preflight");
    std::fs::create_dir(&dir)?;
    let cfg = bulk_xyz_config(false);
    let p = SimVenuePort::new(cfg.primary.clone(), 90.0)?;
    let h = SimVenuePort::new(cfg.hedge.clone(), 90.0)?;
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(0),
        ..Default::default()
    };
    let guard_path = dir.join(format!("{}.daily_loss.json", cfg.pair_id));
    let journal_path = dir.join(format!("{}.journal.jsonl", cfg.pair_id));
    crate::daily_loss::DailyLossGuard::open(
        Some(guard_path),
        cfg.daily_loss_limit_pct,
        200.0,
        utc_day_from_ms(now_unix_ms()),
    )?;
    for expected in ["daily loss limit breached", "already breached today"] {
        let err = run_guarded_pair_loop(
            cfg.clone(),
            p.clone(),
            h.clone(),
            &opts,
            ShutdownLatch::new(),
            |_| None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(expected));
        let summary = ExecutionJournal::check_clean_restart(&journal_path)?;
        assert_eq!(summary.total_records, 0);
        assert_eq!(summary.last_completed_epoch, None);
        for port in [&p, &h] {
            assert_eq!(port.book_queries(), 0);
            assert_eq!(port.cancel_calls(), 0);
            assert!(port.submitted_orders().is_empty());
            // A subsequent healthy equity observation cannot reset today's persisted stop.
            port.set_equity(100.0);
        }
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn single_recovery_and_startup_refuse_a_clean_portfolio_slot_before_writes() -> Result<()> {
    use crate::runtime::pair_basis_portfolio::{
        PairPortfolioFlattenOptions, run_single_flatten_once,
    };
    let dir = temp_state_dir("other_route");
    std::fs::create_dir_all(&dir)?;
    let mut cfg = bulk_xyz_config(true);
    let flatten = PairPortfolioFlattenOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        ..Default::default()
    };
    let error = run_single_flatten_once(&cfg, &flatten).await.unwrap_err();
    assert!(error.to_string().contains("dry-run"));
    cfg.dry_run = false;
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0)?;
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0)?;
    let path = dir.join(format!("{}.journal.jsonl", cfg.pair_id));
    let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
    journal.write_session_start(
        OrderIdentityScope::portfolio("other")
            .namespace(&cfg)
            .session_venue([&p, &h]),
        OrderIdentityScope::PORTFOLIO_TRACK,
        &cfg.pair_id,
        JournalNs(1),
    )?;
    journal.write_clean_shutdown(JournalNs(2))?;
    drop(journal);
    let before = std::fs::read(&path)?;
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        max_duration_secs: Some(1),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(
        cfg,
        p.clone(),
        h.clone(),
        &opts,
        ShutdownLatch::new(),
        |_| None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("another pair or route"));
    assert_eq!(p.account_queries() + h.account_queries(), 0);
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(
        ExecutionJournal::check_clean_restart(&path)?.next_session_epoch,
        2
    );
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test]
async fn refuses_duplicate_process_lock() {
    let dir = temp_state_dir("dup_lock");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let cfg = bulk_xyz_config(true);
    let _held = ProcessLockGuard::acquire(dir.join("bulk_xyz_mu_test.lock")).expect("hold lock");
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p");
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h");
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        poll_ms: 5,
        max_duration_secs: Some(1),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(cfg, p, h, &opts, ShutdownLatch::new(), |_| None)
        .await
        .expect_err("must refuse duplicate lock");
    assert!(err.to_string().contains("already held"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clean_dry_run_session_verifies_shutdown_and_allows_clean_restart() {
    let dir = temp_state_dir("clean_restart");
    let cfg = bulk_xyz_config(true);
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p");
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h");
    p.set_book(fresh_book(75000, 75005));
    h.set_book(fresh_book(75000, 75005));

    let latch = ShutdownLatch::new();
    let latch_trip = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        latch_trip.trigger();
    });
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        poll_ms: 5,
        reconcile_interval_ms: 500,
        max_duration_secs: Some(5),
        ..Default::default()
    };
    let rep1 = run_guarded_pair_loop(cfg.clone(), p, h, &opts, latch, |_| None)
        .await
        .expect("clean run 1");
    assert!(rep1.clean_shutdown_verified);
    assert_eq!(rep1.session_epoch, 1);
    assert!(rep1.metrics.ticks >= 1);

    // Second run must cleanly open next epoch on the same journal.
    let p2 = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p2");
    let h2 = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h2");
    p2.set_book(fresh_book(75000, 75005));
    h2.set_book(fresh_book(75000, 75005));
    let latch2 = ShutdownLatch::new();
    latch2.trigger();
    let rep2 = run_guarded_pair_loop(cfg, p2, h2, &opts, latch2, |_| None)
        .await
        .expect("clean run 2");
    assert!(rep2.clean_shutdown_verified);
    assert_eq!(rep2.session_epoch, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shutdown_account_failure_records_unverified_and_blocks_restart() {
    let dir = temp_state_dir("dirty_shutdown");
    let cfg = bulk_xyz_config(true);
    let p = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p");
    let h = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h");
    p.set_book(fresh_book(75000, 75005));
    h.set_book(fresh_book(75000, 75005));

    // Succeed on initial preflight, then fail on shutdown query!
    let p_clone = p.clone();
    let latch = ShutdownLatch::new();
    let latch_trip = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        p_clone.fail_next_account_queries(2);
        latch_trip.trigger();
    });
    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        poll_ms: 5,
        reconcile_interval_ms: 60_000,
        max_duration_secs: Some(5),
        ..Default::default()
    };
    let err = run_guarded_pair_loop(cfg.clone(), p, h, &opts, latch, |_| None)
        .await
        .expect_err("must fail closed on shutdown account query failure");
    assert!(err.to_string().contains("shutdown unverified"));

    // Subsequent restart MUST be blocked until operator reconciles the journal!
    let p2 = SimVenuePort::new(cfg.primary.clone(), 100.0).expect("p2");
    let h2 = SimVenuePort::new(cfg.hedge.clone(), 100.0).expect("h2");
    let err2 = run_guarded_pair_loop(cfg, p2, h2, &opts, ShutdownLatch::new(), |_| None)
        .await
        .expect_err("restart must be blocked by dirty journal");
    assert!(err2.to_string().contains("prior shutdown unverified"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_latch_blocks_new_entries_and_exits_cleanly_once_open_slot_flattens() {
    use crate::runtime::pair_basis_portfolio::{
        PortfolioRiskCaps, run_guarded_portfolio_loop_with_drain,
    };
    use crate::runtime::venue_port::adapters::SimOrderOutcome;

    let dir = temp_state_dir("drain_flat");
    let mut cfg_a = bulk_xyz_config(false);
    cfg_a.pair_id = "drain_slot_a".to_owned();
    cfg_a.primary.venue = VenueKind::TradeXyz;
    cfg_a.primary.market = "xyz:MU".to_owned();
    cfg_a.hedge.venue = VenueKind::Entropy;
    cfg_a.hedge.market = "io:MU".to_owned();
    cfg_a.entry_bp = 5.0;
    cfg_a.exit_bp = 0.0;
    cfg_a.persist_ms = 0;

    let mut cfg_b = cfg_a.clone();
    cfg_b.pair_id = "drain_slot_b".to_owned();
    cfg_b.primary.market = "xyz:NVDA".to_owned();
    cfg_b.hedge.market = "io:NVDA".to_owned();

    let pa = SimVenuePort::new(cfg_a.primary.clone(), 200.0).expect("pa");
    let ha = SimVenuePort::new(cfg_a.hedge.clone(), 200.0).expect("ha");
    let pb = SimVenuePort::new(cfg_b.primary.clone(), 200.0).expect("pb");
    let hb = SimVenuePort::new(cfg_b.hedge.clone(), 200.0).expect("hb");

    // Slot A starts with a profitable ~50 bp entry opportunity; Slot B starts flat (0 bp).
    pa.set_book(fresh_book(1000, 1001));
    ha.set_book(fresh_book(1006, 1007));
    pb.set_book(fresh_book(1000, 1001));
    hb.set_book(fresh_book(1000, 1001));
    pa.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    ha.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    let drain = ShutdownLatch::new();
    let drain_bg = drain.clone();
    let pa_bg = pa.clone();
    let ha_bg = ha.clone();
    let pb_bg = pb.clone();
    let hb_bg = hb.clone();
    tokio::spawn(async move {
        // Wait until Slot A has opened its paired position.
        for _ in 0..100 {
            if !pa_bg.position().is_zero() && !ha_bg.position().is_zero() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Arm drain mode, then offer a huge ~50 bp entry on Slot B (MUST be blocked!).
        drain_bg.trigger();
        pb_bg.set_book(fresh_book(1000, 1001));
        hb_bg.set_book(fresh_book(1006, 1007));
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Now converge Slot A so it exits cleanly and triggers drain_flat_complete.
        pa_bg.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        ha_bg.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        pa_bg.set_book(fresh_book(1003, 1004));
        ha_bg.set_book(fresh_book(1000, 1001));
    });

    let opts = PairBasisRunOptions {
        state_dir: dir.clone(),
        poll_ms: 5,
        reconcile_interval_ms: 60_000,
        max_duration_secs: Some(5),
        confirm_live_canary: true,
        ..Default::default()
    };
    let rep = run_guarded_portfolio_loop_with_drain(
        "drain_test_portfolio",
        PortfolioRiskCaps::from_max_notional(200.0),
        vec![
            (cfg_a, pa.clone(), ha.clone()),
            (cfg_b, pb.clone(), hb.clone()),
        ],
        &opts,
        ShutdownLatch::new(),
        drain,
        |_, _, _| None,
    )
    .await
    .expect("drain run must exit cleanly");
    assert_eq!(rep.stop_reason, "drain_flat_complete");
    assert!(rep.all_clean_shutdown_verified);
    assert_eq!(rep.pairs[0].metrics.executed_entries, 1);
    assert_eq!(rep.pairs[0].metrics.executed_exits, 1);
    assert_eq!(
        rep.pairs[1].metrics.executed_entries, 0,
        "drain mode MUST block new entries on flat slots"
    );
    assert!(pb.submitted_orders().is_empty() && hb.submitted_orders().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}
