use super::super::{PairBasisRunOptions, PortfolioRiskCaps, run_guarded_portfolio_loop_with_caps};
use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::PairBasisConfig;
use aleph_domain::{Clock, SystemClock};
use rust_decimal::Decimal;

#[test]
fn cash_tests_legacy_net_edge_only_for_clean_paired_fills() {
    let net = |complete, unwind, residual| {
        cash::clean_net_edge_bps(Some(20.0), 3.15, complete, unwind, residual)
    };
    let zero = Decimal::ZERO;
    let half = Decimal::new(5, 1);
    assert_eq!(net(true, zero, zero), Some(16.85));
    assert_eq!(net(true, half, zero), None);
    assert_eq!(net(true, zero, half), None);
    assert_eq!(net(false, zero, zero), None);
}

fn blank_tel() -> PortfolioTelemetry {
    PortfolioTelemetry {
        sink: None,
        pending_session: None,
        venue_accounts: BTreeMap::new(),
        venue_account_observed_ms: BTreeMap::new(),
        venue_intra_margin_consumed: BTreeMap::new(),
        slot_intra_margin_consumed: BTreeMap::new(),
        venue_cooldowns: BTreeMap::new(),
        venue_shutdown_fence_until: [0;
            crate::runtime::pair_basis_portfolio::slot_caps::VENUE_SLOT_CAP_LEN],
        use_shared_rest_load: false,
        session_start_equity: 0.0,
        daily_loss: None,
        portfolio_halted: false,
        portfolio_halt_state: HaltState::Running,
        last_snapshot: None,
    }
}

#[test]
fn venue_equity_is_deduplicated_across_heterogeneous_slots() {
    let mut tel = blank_tel();
    let acct = |eq: f64, avail: f64| VenueAccountState {
        equity_usd: eq,
        available_margin_usd: avail,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        observed_at_ms: 1_700_000_000_000,
        is_authoritative: true,
    };
    tel.record_venue_account("trade_xyz", &acct(51.0, 40.0));
    tel.record_venue_account("entropy", &acct(22.0, 22.0));
    tel.record_venue_account("arcus", &acct(100.88, 82.0));
    tel.record_venue_account("trade_xyz", &acct(51.0, 40.0));
    tel.finalize_session_start();

    assert!((tel.total_equity_usd() - 173.88).abs() < 1e-9);
    assert!((tel.total_available_margin_usd() - 144.0).abs() < 1e-9);
    assert!((tel.session_start_equity - 173.88).abs() < 1e-9);

    assert!(tel.venue_allows_entry("entropy", 0.0, 20.0, 0.70, 1.5));
    assert!(!tel.venue_allows_entry("entropy", 20.0, 20.0, 0.70, 1.5));
    assert!(tel.venue_allows_entry("trade_xyz", 40.0, 20.0, 0.70, 1.5));
    tel.record_venue_account("entropy", &acct(20.0, 5.0));
    assert!(!tel.venue_allows_entry("entropy", 0.0, 10.0, 0.70, 1.5));
    assert!(!tel.venue_allows_entry("bulk", 0.0, 10.0, 0.70, 1.5));

    // Intra-window burst entries reduce effective available margin until reconcile refreshes it.
    tel.record_venue_account("arcus", &acct(100.0, 50.0));
    assert!(tel.venue_allows_entry("arcus", 0.0, 20.0, 0.70, 1.5));
    tel.record_intra_window_margin_entry("arcus", 21.0);
    assert!(!tel.venue_allows_entry("arcus", 0.0, 20.0, 0.70, 1.5));
    tel.release_intra_window_margin_exit("arcus", 10.0);
    assert!(tel.venue_allows_entry("arcus", 0.0, 20.0, 0.70, 1.5));
    tel.record_intra_window_margin_entry("arcus", 15.0);
    assert!(!tel.venue_allows_entry("arcus", 0.0, 20.0, 0.70, 1.5));
    tel.record_venue_account("arcus", &acct(100.0, 50.0));
    assert!(tel.venue_allows_entry("arcus", 0.0, 20.0, 0.70, 1.5));

    // TwoLegGross basis doubles open + incoming clip notional against the portfolio cap.
    let win = Some((0, u64::MAX));
    assert_eq!(
        portfolio_notional_entry_block_reason_with_basis(
            win,
            1_000,
            40.0,
            20.0,
            100.0,
            true,
            true,
            super::super::config::PortfolioNotionalCapBasis::LegacyOneSide,
        ),
        None
    );
    assert_eq!(
        portfolio_notional_entry_block_reason_with_basis(
            win,
            1_000,
            40.0,
            20.0,
            100.0,
            true,
            true,
            super::super::config::PortfolioNotionalCapBasis::TwoLegGross,
        ),
        Some("portfolio_notional_cap")
    );
}

#[test]
fn snapshot_emits_daily_loss_fields_and_portfolio_halt_regime() {
    let mut tel = blank_tel();
    let now = 1_700_000_000_000_u64;
    let dl = DailyLossGuard::open(None, 0.05, 200.0, utc_day_from_ms(now)).unwrap();
    tel.record_venue_account(
        "trade_xyz",
        &VenueAccountState {
            equity_usd: 192.0,
            available_margin_usd: 150.0,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            observed_at_ms: now,
            is_authoritative: true,
        },
    );
    tel.finalize_session_start();
    tel.set_daily_loss_snapshot(dl.snapshot());
    let empty: [PairBasisCoordinator<SimVenuePort, SimVenuePort>; 0] = [];
    let snap = tel.build_snapshot(&empty);
    let snap_dl = snap.daily_loss.expect("daily_loss populated for Oasis");
    assert!((snap_dl.daily_loss_start_equity - 200.0).abs() < 1e-9);
    assert!((snap_dl.daily_loss_limit_pct - 0.05).abs() < 1e-9);
    assert_eq!(snap.defense_regime, Some("normal"));
    assert_eq!((snap.active_orders, snap.orders_rejected), (0, 0));
    assert_eq!(snap.pending_exposure, 0.0);

    tel.set_portfolio_halted(true);
    let halted_snap = tel.build_snapshot(&empty);
    assert_eq!(halted_snap.defense_regime, Some("halt"));
}

#[test]
fn transient_and_rate_limit_backoff_scales_and_caps_at_15s() {
    assert!(looks_like_rate_limit("HTTP 429 Too Many Requests"));
    assert!(looks_like_rate_limit("venue rate_limit exceeded"));
    assert!(!looks_like_rate_limit("HTTP 502 Bad Gateway"));

    assert_eq!(transient_error_backoff_ms(1, true), 2_000);
    assert_eq!(transient_error_backoff_ms(2, true), 4_000);
    assert_eq!(transient_error_backoff_ms(3, true), 8_000);
    assert_eq!(transient_error_backoff_ms(4, true), 15_000);
    assert_eq!(transient_error_backoff_ms(9, true), 15_000);

    assert_eq!(transient_error_backoff_ms(1, false), 250);
    assert_eq!(transient_error_backoff_ms(2, false), 500);
    assert_eq!(transient_error_backoff_ms(3, false), 1_000);
    assert_eq!(transient_error_backoff_ms(8, false), 15_000);

    let mut tel = blank_tel();
    let t0 = 1_700_000_000_000_u64;
    assert_eq!(
        tel.record_pair_error(
            "arcus",
            "trade_xyz",
            "failed to query primary venue account: HTTP 429",
            t0
        ),
        2_000
    );
    assert!(tel.venue_in_cooldown("arcus", t0 + 500));
    assert!(!tel.venue_in_cooldown("trade_xyz", t0 + 500));
    assert!(!tel.venue_in_cooldown("entropy", t0 + 500));
    assert_eq!(
        tel.record_pair_error("arcus", "trade_xyz", "HTTP 429", t0 + 500),
        4_000
    );
    assert!(tel.venue_in_cooldown("arcus", t0 + 4_400));
    assert!(tel.venue_in_cooldown("trade_xyz", t0 + 2_400));
    assert!(!tel.venue_in_cooldown("entropy", t0 + 500));
    assert!(!tel.venue_in_cooldown("arcus", t0 + 4_500));
    tel.record_venue_healthy("arcus", t0 + 4_500);
    assert_eq!(
        tel.record_pair_error("arcus", "trade_xyz", "primary HTTP 429", t0 + 5_000),
        2_000
    );
}

fn sim_spec(venue: VenueKind, market: &str, ccy: &str, taker_bp: f64) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some(ccy.to_owned()),
        maker_fee_bps: 0.3,
        taker_fee_bps: taker_bp,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn sim_book(now: u64, bid: i64, ask: i64) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        now,
        now,
        Decimal::new(bid, 2),
        Decimal::from(100),
        Decimal::new(ask, 2),
        Decimal::from(100),
    )
    .unwrap()
}

fn sim_slot(
    id: &str,
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    entry_bp: f64,
    pb: NormalizedLegBook,
    hb: NormalizedLegBook,
) -> (PairBasisConfig, SimVenuePort, SimVenuePort) {
    let cfg = PairBasisConfig {
        pair_id: id.to_owned(),
        primary: primary.clone(),
        hedge: hedge.clone(),
        entry_bp,
        exit_bp: 50.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 10.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        leg2_entry_slip_reserve_bps: None,
        post_leg1_min_roundtrip_net_bps: None,
        passive_exit_min_notional_mult: None,
        passive_exit_wait_ms: 0,
        non_blocking_passive_supervision: false,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        passive_exit_rth_fee_scaled_ioc: None,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
        entry_take_fraction: 1.0,
        leg2_liquidity_guard: Default::default(),
        market_meta: Default::default(),
        max_incomplete_cash_cycles: 3,
        base_imr_fraction: None,
        off_hours_imr_multiplier: None,
        session_bands: None,
        kalman_basis: None,
    };
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(pb);
    h.set_book(hb);
    for _ in 0..2 {
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    }
    (cfg, p, h)
}

#[tokio::test]
async fn portfolio_prioritizes_open_exits_then_highest_net_edge_across_heterogeneous_venues() {
    let now = SystemClock.now_unix_ms();
    let s0 = sim_slot(
        "arc_xyz_rklb",
        sim_spec(VenueKind::Arcus, "RKLB-USD", "USDG", 2.25),
        sim_spec(VenueKind::TradeXyz, "xyz:RKLB", "USDC", 0.90),
        10.0,
        sim_book(now, 9999, 10000),
        sim_book(now, 10011, 10012),
    );
    let s1 = sim_slot(
        "xyz_io_ewy",
        sim_spec(VenueKind::TradeXyz, "xyz:EWY", "USDC", 0.90),
        sim_spec(VenueKind::Entropy, "io:EWY", "USDC", 0.90),
        6.0,
        sim_book(now, 9999, 10000),
        sim_book(now, 10010, 10011),
    );
    let s2 = sim_slot(
        "xyz_io_outlier",
        sim_spec(VenueKind::TradeXyz, "xyz:SOXS", "USDC", 0.90),
        sim_spec(VenueKind::Entropy, "io:SOXS", "USDC", 0.90),
        6.0,
        sim_book(now, 9999, 10000),
        sim_book(now, 10120, 10121),
    );

    let mut fx_fn = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let coords: Vec<_> = [&s0, &s1, &s2]
        .into_iter()
        .map(|(c, p, h)| {
            PairBasisCoordinator::new(c.clone(), p.clone(), h.clone(), 200.0, 20_000, None).unwrap()
        })
        .collect();
    assert_eq!(
        prioritize_slot_indices(&coords, now, &mut fx_fn),
        vec![1, 0, 2]
    );

    let state_dir = std::env::temp_dir().join(format!("pb-rank-{}", uuid::Uuid::new_v4()));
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
        tokio::time::sleep(Duration::from_millis(50)).await;
        latch_c.trigger();
    });
    let rep = run_guarded_portfolio_loop_with_caps(
        "net_edge_rank",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 25.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![s0, s1, s2],
        &opts,
        latch,
        fx_fn,
    )
    .await
    .unwrap();
    assert!(rep.all_clean_shutdown_verified);
    assert_eq!(rep.pairs[0].metrics.executed_entries, 0);
    assert_eq!(rep.pairs[1].metrics.executed_entries, 1);
    assert_eq!(rep.pairs[2].metrics.executed_entries, 0);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn venue_reconcile_fault_cools_faulted_venue_without_stalling_healthy_venues() {
    let now = SystemClock.now_unix_ms();
    let s_arc = sim_slot(
        "arc_xyz_rklb",
        sim_spec(VenueKind::Arcus, "RKLB-USD", "USDG", 2.25),
        sim_spec(VenueKind::TradeXyz, "xyz:RKLB", "USDC", 0.9),
        10.0,
        sim_book(now, 9999, 10000),
        sim_book(now, 10000, 10001),
    );
    let mut s_io = sim_slot(
        "xyz_io_ewy",
        sim_spec(VenueKind::TradeXyz, "xyz:EWY", "USDC", 0.9),
        sim_spec(VenueKind::Entropy, "io:EWY", "USDC", 0.9),
        6.0,
        sim_book(now, 9999, 10000),
        sim_book(now, 10000, 10001),
    );
    // Isolate the venue cooldown from stop-time rejection of a two-clip position.
    s_io.0.max_order_usd = 50.;
    let arc_port = s_arc.1.clone();
    let state_dir = std::env::temp_dir().join(format!("pb-iso-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 40,
        max_duration_secs: Some(3),
    };
    let latch = ShutdownLatch::new();
    let latch_c = latch.clone();
    let io_port = s_io.1.clone();
    let io_hedge = s_io.2.clone();
    let mut injected = false;
    let mut progressed_during_cooldown = false;
    let mut resumed_after_verification = false;
    let rep = run_guarded_portfolio_loop_with_caps(
        "venue_iso",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![s_arc, s_io],
        &opts,
        latch,
        |_, _, ts| {
            // Drive the fault from the first post-startup tick, not elapsed fsync time.
            // Make the healthy slot profitable only after the first failed sweep.
            let n = arc_port.account_queries();
            if !injected {
                assert_eq!(n, 1);
                arc_port.fail_next_account_queries(1);
                injected = true;
            } else if n == 2 {
                assert!(io_port.submitted_orders().is_empty());
                progressed_during_cooldown |= io_port.account_queries() >= 3;
                io_hedge.set_book(sim_book(ts, 10015, 10016));
            } else if n >= 3 && !io_port.position().is_zero() {
                resumed_after_verification = true;
                latch_c.trigger();
            }
            Some(FxQuote::new(1.0, 1.0, ts))
        },
    )
    .await
    .unwrap();
    assert!(injected && progressed_during_cooldown && resumed_after_verification);
    assert!(rep.all_clean_shutdown_verified);
    assert!(rep.pairs[1].metrics.executed_entries >= 1);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn persistent_portfolio_daily_loss_guard_blocks_same_day_restart_after_drawdown() {
    let now = SystemClock.now_unix_ms();
    let state_dir = std::env::temp_dir().join(format!("pb-dl-persist-{}", uuid::Uuid::new_v4()));
    let mk_pair = |eq_p: f64, eq_h: f64| {
        let primary = sim_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC", 0.9);
        let hedge = sim_spec(VenueKind::Entropy, "io:NVDA", "USDC", 0.9);
        let (cfg, _, _) = sim_slot(
            "xyz_io_nvda",
            primary.clone(),
            hedge.clone(),
            50.0, // high entry_bp so no trades occur
            sim_book(now, 10000, 10001),
            sim_book(now, 10000, 10001),
        );
        let p = SimVenuePort::new(primary, eq_p).unwrap();
        let h = SimVenuePort::new(hedge, eq_h).unwrap();
        p.set_book(sim_book(now, 10000, 10001));
        h.set_book(sim_book(now, 10000, 10001));
        (cfg, p, h)
    };
    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 100,
        max_duration_secs: Some(1),
    };
    // Session 1 establishes persisted $200.00 baseline (5% limit -> $190.00 breach floor).
    let latch1 = ShutdownLatch::new();
    let latch1_c = latch1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        latch1_c.trigger();
    });
    let rep1 = run_guarded_portfolio_loop_with_caps(
        "dl_persist",
        PortfolioRiskCaps::from_max_notional(100.0),
        vec![mk_pair(100.0, 100.0)],
        &opts,
        latch1,
        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
    )
    .await
    .unwrap();
    assert!(rep1.all_clean_shutdown_verified);
    assert!(
        state_dir
            .join("portfolio__dl_persist.daily_loss.json")
            .is_file()
    );
    assert!(!state_dir.join("xyz_io_nvda.daily_loss.json").is_file());

    // Session 2 restarts on the SAME UTC day with reduced equity ($185.00 = -7.5% drawdown):
    // persisted baseline MUST refuse restart instead of resetting baseline to $185!
    let err = run_guarded_portfolio_loop_with_caps(
        "dl_persist",
        PortfolioRiskCaps::from_max_notional(100.0),
        vec![mk_pair(92.5, 92.5)],
        &opts,
        ShutdownLatch::new(),
        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err:#}")
            .to_ascii_lowercase()
            .contains("daily loss"),
        "{err:#}"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn cross_venue_hedged_pnl_shift_does_not_false_halt_shared_venue_portfolio() {
    let now = SystemClock.now_unix_ms();
    let state_dir = std::env::temp_dir().join(format!("pb-hedged-pnl-{}", uuid::Uuid::new_v4()));
    let mk = |id: &str, v1: VenueKind, m1: &str, c1: &str, v2: VenueKind, m2: &str, c2: &str| {
        let p_spec = sim_spec(v1, m1, c1, 0.9);
        let h_spec = sim_spec(v2, m2, c2, 0.9);
        let (cfg, _, _) = sim_slot(
            id,
            p_spec.clone(),
            h_spec.clone(),
            50.0,
            sim_book(now, 10000, 10001),
            sim_book(now, 10000, 10001),
        );
        let p = SimVenuePort::new(p_spec, 100.0).unwrap();
        let h = SimVenuePort::new(h_spec, 100.0).unwrap();
        p.set_book(sim_book(now, 10000, 10001));
        h.set_book(sim_book(now, 10000, 10001));
        (cfg, p, h)
    };
    // Slot 0: Arcus ($100) <-> TradeXYZ ($100); Slot 1: TradeXYZ ($100) <-> Entropy ($100).
    // Deduplicated total equity = $300 (5% daily loss limit -> $285 floor).
    let s0 = mk(
        "shared_id",
        VenueKind::Arcus,
        "NVDA-USD",
        "USDG",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        "USDC",
    );
    let s1 = mk(
        "xyz_io_mu",
        VenueKind::TradeXyz,
        "xyz:MU",
        "USDC",
        VenueKind::Entropy,
        "io:MU",
        "USDC",
    );
    let xyz0 = s0.2.clone();
    let xyz1 = s1.1.clone();
    let io1 = s1.2.clone();

    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 15,
        max_duration_secs: Some(1),
    };
    let latch = ShutdownLatch::new();
    let latch_c = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(8)).await;
        // Profitable hedged move on Slot 1: TradeXYZ -$11 ($89), Entropy +$13 ($113) -> net +$2!
        // Slot 0's 2-venue sum drops $200 -> $189 (-5.5%), which MUST NOT false-halt the portfolio!
        xyz0.set_equity(89.0);
        xyz1.set_equity(89.0);
        io1.set_equity(113.0);
        tokio::time::sleep(Duration::from_millis(45)).await;
        latch_c.trigger();
    });
    // Intentionally set portfolio_id == slot 0 pair_id ("shared_id") to verify zero filename collision!
    let rep = run_guarded_portfolio_loop_with_caps(
        "shared_id",
        PortfolioRiskCaps::from_max_notional(100.0),
        vec![s0, s1],
        &opts,
        latch,
        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
    )
    .await
    .unwrap();
    assert_eq!(rep.stop_reason, "shutdown_signal");
    assert!(rep.all_clean_shutdown_verified);
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[tokio::test]
async fn prepare_from_slots_defers_telemetry_file_creation_until_open_session() {
    let now = SystemClock.now_unix_ms();
    let dir = std::env::temp_dir().join(format!("pb-tel-defer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let p_spec = sim_spec(VenueKind::Arcus, "NVDA-USD", "USDG", 0.9);
    let h_spec = sim_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC", 0.9);
    let slot = sim_slot(
        "arcus_xyz_nvda",
        p_spec,
        h_spec,
        50.0,
        sim_book(now, 10000, 10001),
        sim_book(now, 10000, 10001),
    );
    let slots = vec![slot];
    let mut tel = PortfolioTelemetry::prepare_from_slots("defer_demo", now, &slots);
    assert!(tel.sink.is_none());
    assert!(tel.pending_session.is_some());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    tel.open_session_in_dir(&dir);
    assert!(tel.sink.is_some());
    assert!(tel.pending_session.is_none());
    let empty: [PairBasisCoordinator<SimVenuePort, SimVenuePort>; 0] = [];
    tel.finish(&empty).await;

    let files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    let content = std::fs::read_to_string(&files[0]).unwrap();
    assert!(content.contains("\"type\":\"session\""));
    assert!(content.contains("\"quote_consumption\""));
    assert!(content.contains("\"type\":\"stopped\""));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn portfolio_loop_two_leg_gross_policy_blocks_second_slot_when_gross_cap_exceeded() {
    use super::super::{
        PortfolioLoopPolicy, PortfolioNotionalCapBasis, run_guarded_portfolio_loop_with_policy,
    };
    let now = SystemClock.now_unix_ms();
    let run_with_basis = |basis: PortfolioNotionalCapBasis| async move {
        let state_dir = std::env::temp_dir().join(format!("pb-gross-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            state_dir: state_dir.clone(),
            confirm_live_canary: true,
            poll_ms: 10,
            reconcile_interval_ms: 60_000,
            max_duration_secs: None,
            ..Default::default()
        };
        let p_spec = sim_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC", 0.9);
        let h_spec = sim_spec(VenueKind::Entropy, "io:NVDA", "USDC", 0.9);
        let p2_spec = sim_spec(VenueKind::TradeXyz, "xyz:AMD", "USDC", 0.9);
        let h2_spec = sim_spec(VenueKind::Entropy, "io:AMD", "USDC", 0.9);
        let s1 = sim_slot(
            "nvda",
            p_spec,
            h_spec,
            6.0,
            sim_book(now, 10012, 10013),
            sim_book(now, 10000, 10001),
        );
        let s2 = sim_slot(
            "amd",
            p2_spec,
            h2_spec,
            6.0,
            sim_book(now, 10012, 10013),
            sim_book(now, 10000, 10001),
        );
        let latch = ShutdownLatch::new();
        let latch_bg = latch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            latch_bg.trigger();
        });
        let rep = run_guarded_portfolio_loop_with_policy(
            "gross_cap_e2e",
            PortfolioRiskCaps {
                portfolio_max_notional_usd: 48.0,
                max_venue_margin_util: 0.95,
                max_venue_leverage: 10.0,
            },
            PortfolioLoopPolicy {
                notional_cap_basis: basis,
                ..Default::default()
            },
            vec![s1, s2],
            &opts,
            latch,
            ShutdownLatch::new(),
            |_, _, _| None,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(&state_dir);
        rep.pairs
            .iter()
            .map(|p| p.metrics.executed_entries)
            .sum::<u64>()
    };

    // With $48 cap, $10 min_order_notional_usd, and two $20 clips:
    // - LegacyOneSide: 20 + 20 = 40 <= 48 (rem $8 < $10 min) -> BOTH slots enter once (2 entries).
    // - TwoLegGross:   2 * 20 = 40 <= 48 (rem $4 < $10 min) -> slot 1 enters, slot 2 blocked (1 entry).
    assert_eq!(
        run_with_basis(PortfolioNotionalCapBasis::LegacyOneSide).await,
        2
    );
    assert_eq!(
        run_with_basis(PortfolioNotionalCapBasis::TwoLegGross).await,
        1
    );
}

#[tokio::test]
async fn m51_snapshot_ext_reports_usd_residual_halt_states_rtt_resets_and_step_drift() {
    use crate::runtime::venue_port::LegRole;
    use crate::strategy::pair_basis::{OrderIdentityScope, PairCycleCash, PairStepOutcome};

    struct DriftPort {
        inner: SimVenuePort,
        auth_step: Option<Decimal>,
    }

    #[async_trait::async_trait]
    impl VenuePort for DriftPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.inner.spec()
        }
        fn authoritative_step_size(&self) -> Option<Decimal> {
            self.auth_step
        }
        async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(&self, now_ms: u64) -> anyhow::Result<VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(
            &self,
            req: &crate::runtime::venue_port::VenueOrderReq,
        ) -> anyhow::Result<crate::runtime::venue_port::VenueOrderResult> {
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> anyhow::Result<usize> {
            self.inner.cancel_all().await
        }
    }

    let now = 1_700_000_000_000_u64;
    let today = utc_day_from_ms(now);
    let make_coord =
        |pair_id: &str, p_sym: &str, h_sym: &str, px_cents: i64, auth_step: Option<Decimal>| {
            let p_spec = sim_spec(VenueKind::TradeXyz, p_sym, "USDC", 0.9);
            let h_spec = sim_spec(VenueKind::Entropy, h_sym, "USDC", 0.9);
            let (cfg, p_sim, h_sim) = sim_slot(
                pair_id,
                p_spec,
                h_spec,
                50.0,
                sim_book(now, px_cents, px_cents + 1),
                sim_book(now, px_cents, px_cents + 1),
            );
            let p = DriftPort {
                inner: p_sim,
                auth_step,
            };
            let h = DriftPort {
                inner: h_sim,
                auth_step: None,
            };
            PairBasisCoordinator::new_for_portfolio(
                cfg,
                p,
                h,
                200.0,
                today,
                None,
                OrderIdentityScope::portfolio("m51_test"),
            )
            .unwrap()
        };

    // High-price equity ($500) with 0.1 share residual = $50 USD > low-price equity ($10) with 1.0 share = $10 USD!
    // Primary on expensive pair has authoritative_step_size drift (0.001 -> 0.0000001).
    let mut c_hi = make_coord(
        "xyz_io_highpx",
        "xyz:HI",
        "io:HI",
        50_000,
        Some(Decimal::new(1, 7)),
    );
    let mut c_lo = make_coord("xyz_io_lowpx", "xyz:LO", "io:LO", 1_000, None);
    // Step once to observe books (sets trusted mid on both coords, Hold because edge == 0).
    let _ = c_hi
        .step(
            now,
            None,
            crate::strategy::kalman_basis::SessionRegime::UsRth,
        )
        .await
        .unwrap();
    let _ = c_lo
        .step(
            now,
            None,
            crate::strategy::kalman_basis::SessionRegime::UsRth,
        )
        .await
        .unwrap();

    // Seed residuals via venue reconcile: c_hi has +0.1 share @ $500 = $50, c_lo has +1.0 share @ $10 = $10.
    c_hi.primary_port().inner.set_position(Decimal::new(1, 1));
    c_lo.primary_port().inner.set_position(Decimal::new(1, 0));
    let _ = c_hi.reconcile_from_venues(now + 100).await.unwrap();
    let _ = c_lo.reconcile_from_venues(now + 100).await.unwrap();
    // Single-leg RTT sample alone stays fail-closed (None) until both legs have IOC samples.
    c_hi.record_execution_arrival_rtt_ms(LegRole::Primary, 20.0);
    c_lo.record_execution_arrival_rtt_ms(LegRole::Hedge, 54.5);

    let mut tel = blank_tel();
    let mut coords = [c_hi, c_lo];
    assert_eq!(tel.build_snapshot_ext(&coords).arrival_rtt_ms, None);

    // Once both legs have IOC samples: c_hi max(10.0, 14.5)=14.5, c_lo max(15.0, 27.25)=27.25.
    coords[0].record_execution_arrival_rtt_ms(LegRole::Hedge, 29.0);
    coords[1].record_execution_arrival_rtt_ms(LegRole::Primary, 30.0);
    let ext = tel.build_snapshot_ext(&coords);
    assert_eq!(ext.halt_state, Some("running"));
    // Legacy confirmed_position is 1.1 shares, dominated by c_lo; true USD residual is ~$60 dominated by c_hi!
    let res_usd = ext
        .unhedged_residual_usd
        .expect("priced USD residual present");
    assert!((res_usd - 60.0).abs() < 0.25, "res_usd={res_usd}");
    assert_eq!(
        ext.worst_residual_pair_id.map(|l| l.as_str().to_owned()),
        Some("xyz_io_highpx".to_owned())
    );
    assert_eq!(ext.residual_progress_resets, Some(0));
    assert_eq!(ext.arrival_rtt_ms, Some(27.25));
    assert_eq!(ext.step_size_drift_count, Some(1));
    assert!(
        ext.step_size_drift_warning
            .unwrap()
            .as_str()
            .contains("xyz_io_highpx:primary")
    );

    // 3-state halt_state progression: running -> risk_flatten_allowed -> uncertain_fail_closed.
    tel.set_portfolio_halted(true);
    assert_eq!(
        tel.build_snapshot_ext(&coords).halt_state,
        Some("risk_flatten_allowed")
    );
    assert_eq!(tel.build_snapshot(&coords).defense_regime, Some("halt"));

    tel.set_portfolio_halt_state(HaltState::UncertainFailClosed);
    assert_eq!(
        tel.build_snapshot_ext(&coords).halt_state,
        Some("uncertain_fail_closed")
    );
    assert_eq!(tel.build_snapshot(&coords).defense_regime, Some("halt"));

    // Missing mid on a non-zero residual MUST return None (no NaN/panic/false $0.00) while naming
    // the unpriced offender even when another slot has a priced residual!
    let mut c_unpriced = make_coord("xyz_io_nomid", "xyz:NM", "io:NM", 10_000, None);
    c_unpriced
        .primary_port()
        .inner
        .set_position(Decimal::new(5, 1));
    let _ = c_unpriced.reconcile_from_venues(now + 200).await.unwrap();
    assert_eq!(c_unpriced.unhedged_residual_usd(), None);
    let mut c_priced_small = make_coord("xyz_io_smallpriced", "xyz:SP", "io:SP", 10_000, None);
    let _ = c_priced_small
        .step(
            now,
            None,
            crate::strategy::kalman_basis::SessionRegime::UsRth,
        )
        .await
        .unwrap();
    c_priced_small
        .primary_port()
        .inner
        .set_position(Decimal::new(1, 1)); // $10.00 priced residual
    let _ = c_priced_small
        .reconcile_from_venues(now + 200)
        .await
        .unwrap();
    assert!(c_priced_small.unhedged_residual_usd().is_some());
    let mixed_unpriced_ext = tel.build_snapshot_ext(&[c_priced_small, c_unpriced]);
    assert_eq!(mixed_unpriced_ext.unhedged_residual_usd, None);
    assert_eq!(
        mixed_unpriced_ext
            .worst_residual_pair_id
            .map(|l| l.as_str().to_owned()),
        Some("xyz_io_nomid".to_owned())
    );

    // End-to-end JSONL file emits pair_basis_cycle + enriched M51 snapshot.
    let dir = std::env::temp_dir().join(format!("pb-m51-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let p_s = sim_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC", 0.9);
    let h_s = sim_spec(VenueKind::Entropy, "io:NVDA", "USDC", 0.9);
    let dummy_slot = sim_slot(
        "xyz_io_nvda",
        p_s,
        h_s,
        50.0,
        sim_book(now, 10000, 10001),
        sim_book(now, 10000, 10001),
    );
    let mut disk_tel = PortfolioTelemetry::prepare_from_slots("m51_disk", now, &[dummy_slot]);
    disk_tel.open_session_in_dir(&dir);
    let outcome = PairStepOutcome::PairedExecuted {
        kind: "enter",
        first_leg: LegRole::Hedge,
        first_leg_passive: false,
        first_filled: Decimal::new(1, 0),
        second_filled: Decimal::new(1, 0),
        orphan_unwound: Decimal::ZERO,
        residual: Decimal::ZERO,
        first_avg_px: Some(Decimal::new(10010, 2)),
        second_avg_px: Some(Decimal::new(10000, 2)),
        realized_edge_bps: Some(10.0),
        est_cycle_fee_bps: 1.8,
        est_fee_usd: 0.036,
        cash: Box::new(PairCycleCash {
            fx_basis: "same_settlement_at_par",
            primary_is_buy: true,
            unwind_avg_px: None,
            trade_cash_usd: Some(Decimal::new(10, 2)),
            est_fee_usd: Some(Decimal::new(36, 3)),
            est_net_cash_usd: Some(Decimal::new(64, 3)),
            gross_notional_usd: Some(Decimal::new(20010, 2)),
            entry_unwind_round_trip_usd: None,
        }),
        exec_ms: 35,
    };
    disk_tel.record_step_outcome(&coords[0], &outcome);
    disk_tel.finish(&coords).await;

    let file = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.iter().any(|v| v["type"] == "pair_basis_cycle"
        && v["pair_id"] == "xyz_io_highpx"
        && v["direction"] == "enter_long_primary"
        && v["est_net_cash_usd"] == 0.064
        && v["exec_ms"] == 35));
    assert!(lines.iter().any(|v| v["type"] == "snapshot"
        && v["halt_state"] == "running"
        && v["worst_residual_pair_id"] == "xyz_io_highpx"
        && v["step_size_drift_count"] == 1));
    let _ = std::fs::remove_dir_all(&dir);
}
