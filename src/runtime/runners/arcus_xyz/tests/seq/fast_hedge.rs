use super::*;

/// Proves that a synchronous HL `FilledAck` dispatches Arcus Leg-2 immediately without
/// blocking on HL `/info` `orderStatus` indexing, AND that `order_by_oid` fallback resolves
/// the HL terminal proof when `orderStatus(cloid)` lags (`unknownOid`).
#[tokio::test]
async fn filled_ack_hedges_arcus_before_hl_reconcile_and_uses_oid_fallback() {
    let mock = Arc::new(Mutex::new(MockVenueState {
        hl_hide_cloid_lookup: true,
        hl_require_arcus_before_oid_found: true,
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.01"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_fast_hedge_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.01"),
    );
    let clock = SystemClock;
    let ctx = LiveStaticCtx {
        pegs: tokio::sync::watch::channel(Default::default()).1,
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        clock: &clock,
        shutdown_done: std::sync::atomic::AtomicBool::new(false),
    };
    let meta = PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        timed_out: false,
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "fast-hedge-oid-fallback".into(),
        kind: "entry_pair",
        arc_px: d("99.0"),
        arc_side: ArcusSide::Buy,
        arc_touch: d("99.0"),
        hl_touch: d("100.0"),
        xyz_limit_px: d("99.9"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: false,
            hedge_leg_is_buy: true,
            hedge_fee_bps: 2.25,
            avoided_arcus_taker_on_hedge: false,
            rationale: "test_fast_hedge".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00009,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };

    let step = execute_sequential_hl_first(&ctx, &mut state, &v, &meta, &probe)
        .await
        .expect("FilledAck must dispatch Arcus Leg-2 immediately and reconcile via oid fallback");
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(state.engine.inv_arc(), d("0.5"));
    assert_eq!(state.engine.inv_xyz(), d("-0.5"));
    assert_eq!(state.basis.arc.position(), d("0.5"));
    assert_eq!(journal.unresolved_count(), 0);
    let g = mock.lock().unwrap();
    assert_eq!(g.arc_placed, vec![(true, false, d("0.5"))]);
    assert_eq!(g.hl_placed, vec![(false, false, d("0.5"))]);
    assert!(
        g.hl_oid_lookup_hits >= 1,
        "expected numeric order_by_oid fallback hit when cloid returned unknownOid"
    );

    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

/// Proves that non-timed-out `exit_pair` clamps HL Leg-1 IOC limit near `arc_touch` (preventing
/// `-9.3 bp` speedbump blowthrough as seen live at 19:02:04Z), while `timed_out = true` preserves
/// full `slippage_bps` for urgent exits.
#[tokio::test]
async fn non_timed_out_exit_clamps_hl_limit_while_timed_out_keeps_full_slippage() {
    let mock = Arc::new(Mutex::new(MockVenueState {
        arc_pos: d("0.46"),
        hl_pos: d("-0.46"),
        hl_reject_ioc: true,
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("86.39"),
        d("86.41"),
        d("86.35"),
        d("86.37"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_exit_bound_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("86.39"),
        d("86.41"),
        d("86.35"),
        d("86.37"),
    );
    cfg.exit_bp = 0.0;
    cfg.oneleg_recovery.leg1_edge_bounded_min_net_bps = Some(2.0);
    state.engine.reconcile_positions(
        d("0.46"),
        d("-0.46"),
        v.sampled_ms,
        v.sampled_ms,
        v.sampled_ms,
    );
    state.basis.arc =
        crate::strategy::arcus_xyz_basis::ArcusLegPnlTracker::new(d("0.46"), Some(d("84.48")));
    let clock = SystemClock;
    let ctx = LiveStaticCtx {
        pegs: tokio::sync::watch::channel(Default::default()).1,
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1000.0,
        gateway: &gateway,
        clock: &clock,
        shutdown_done: std::sync::atomic::AtomicBool::new(false),
    };
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };
    let make_exit_meta = |timed_out: bool, suffix: &str| PairOrderMeta {
        direction_arcus_buy: false,
        reduce_only: true,
        timed_out,
        q: d("0.23"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: format!("exit-bound-{suffix}"),
        kind: "exit_pair",
        arc_px: d("86.28"),
        arc_side: ArcusSide::Sell,
        arc_touch: d("86.39"),
        hl_touch: d("86.37"),
        xyz_limit_px: d("86.47"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: true,
            hedge_leg_is_buy: false,
            hedge_fee_bps: 2.25,
            avoided_arcus_taker_on_hedge: false,
            rationale: "test_exit_bound".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00009,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };

    // 1. Non-timed-out exit: clamped to <= arc_touch * (1 + 2bp) = 86.407..., strictly < 86.47.
    let meta_bounded = make_exit_meta(false, "normal");
    execute_sequential_hl_first(&ctx, &mut state, &v, &meta_bounded, &probe)
        .await
        .unwrap();
    let bounded_px = mock.lock().unwrap().hl_last_limit_px.unwrap();
    assert!(
        bounded_px <= d("86.41") && bounded_px >= d("86.39"),
        "non-timed-out exit must clamp HL buy near arc_touch (got {bounded_px})"
    );

    // 2. Timed-out exit: keeps full static 12 bp slippage_bps limit (86.47).
    let meta_timeout = make_exit_meta(true, "timeout");
    execute_sequential_hl_first(&ctx, &mut state, &v, &meta_timeout, &probe)
        .await
        .unwrap();
    let timeout_px = mock.lock().unwrap().hl_last_limit_px.unwrap();
    assert_eq!(timeout_px, d("86.47"));

    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

/// Regression for the 2026-12-14 19:03:00Z live portfolio DMS deadlock: a single transient
/// `/v1/scheduleCancel` error invalidated `CancelLeaseSupervisor` without recovery, leaving all
/// 18 symbols permanently blocked on `arcus_cancel_lease_required`. Proves `maintain_portfolio_cancel_lease`
/// automatically cancels stray orders, verifies flat/matching positions, reconciles, and re-arms DMS.
#[tokio::test]
async fn portfolio_cancel_lease_recovers_after_transient_schedule_failure() {
    use crate::runtime::app_harness::{
        DmsLeaseSpec, build_dms_supervisor, clock_to_monotonic_instant,
    };
    use crate::runtime::runners::arcus_xyz::portfolio_config::{
        ArcusXyzPortfolioConfig, PortfolioSymbolSpec,
    };
    use crate::runtime::runners::arcus_xyz::portfolio_preflight::maintain_portfolio_cancel_lease;
    use crate::runtime::runners::arcus_xyz::portfolio_state::{
        PortfolioEquityBasis, PortfolioSlot, SharedPortfolioState,
    };
    use crate::runtime::runners::arcus_xyz::utc_day_from_clock;
    use crate::runtime::runners::arcus_xyz::venues::ARCUS_DMS_TRACK_ID;
    use crate::strategy::arcus_xyz_basis::ArcusLegPnlTracker;

    // First `/v1/scheduleCancel` fails (503), second succeeds during automatic recovery!
    let mock = Arc::new(Mutex::new(MockVenueState {
        arc_fail_schedule_cancel_remaining: 1,
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("99.9"),
        d("100.0"),
        d("100.0"),
        d("100.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("portfolio_dms_rec_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, _journal, _gateway, state, _v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("99.9"),
        d("100.0"),
        d("100.0"),
        d("100.1"),
    );
    cfg.require_arcus_cancel_lease = true;
    let clock = SystemClock;
    let today = utc_day_from_clock(&clock);
    let p_cfg = ArcusXyzPortfolioConfig {
        portfolio_max_notional_usd: 60.0,
        base: cfg.clone(),
        symbols: vec![PortfolioSymbolSpec {
            arcus_symbol: cfg.arcus_symbol.clone(),
            hl_coin: cfg.hl_coin.clone(),
            shm_symbol_id: 0,
            entry_bp: None,
            exit_bp: None,
            clip_usd: None,
            max_notional_usd: None,
        }],
    };
    let dms_supervisor = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: 0,
        market_id: None,
        policy: cfg.dms_preset.policy(),
        max_daily_fires: 5,
        today_utc_day: today,
    })
    .unwrap();
    let mut arc_trackers = BTreeMap::new();
    arc_trackers.insert(
        handles.arc_market.market_id,
        ArcusLegPnlTracker::new(Decimal::ZERO, None),
    );
    let mut shared = SharedPortfolioState {
        basis: PortfolioEquityBasis {
            scope: "test".into(),
            allocated: 1000.0,
            limit_pct: 0.05,
            initial_hl_equity: d("1000"),
            arc_trackers,
        },
        daily_loss: DailyLossGuard::open(None, 0.05, 1000.0, today).unwrap(),
        halt_gate: PersistentHaltGate::open(None).unwrap(),
        mtm_store: MtmStopStore::open(&cfg),
        dms_supervisor,
        order_budget: build_multi_bucket_order_budget(&cfg).unwrap(),
        risk_pipeline: PreTradeRiskPipeline::new(60.0).unwrap(),
        session_eq: 1000.0,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        last_lease_recovery_mono_ns: None,
        consecutive_residual_rejects: 0,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        process_started_mono_ns: clock.now_monotonic_ns().0,
    };
    let slots = vec![PortfolioSlot {
        cfg: cfg.clone(),
        arc_market: handles.arc_market.clone(),
        hl_market: handles.hl_market.clone(),
        shm_feed: None,
        engine: state.engine,
        corp_tracker:
            crate::runtime::runners::arcus_xyz::corporate_actions::CorporateActionTracker::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1",
                &cfg,
            ),
        last_arc_snap: None,
        pending_markouts: VecDeque::new(),
    }];
    let mut mids = BTreeMap::new();
    mids.insert(handles.arc_market.market_id, d("100.0"));

    // Lease starts unarmed -> first renewal hits 503 -> invalidates -> immediately runs recovery
    // (cancel_all -> open_orders -> account batch -> mark_reconciled -> scheduleCancel 200 OK)!
    let recovered_batch =
        maintain_portfolio_cancel_lease(&p_cfg, &handles, &slots, &mut shared, &mut mids, &clock)
            .await
            .expect("transient /v1/scheduleCancel failure must auto-recover without deadlocking");
    assert!(
        recovered_batch.is_some(),
        "expected fresh account batch from recovery"
    );
    assert!(
        shared.dms_supervisor.allows_new_exposure(
            ARCUS_DMS_TRACK_ID,
            clock_to_monotonic_instant(&clock),
            today
        ),
        "DMS lease must allow new exposure immediately after recovery"
    );
    assert_eq!(shared.consecutive_lease_errors, 0);
    // Empty Arcus openOrders must skip global cancelAllOrders (avoiding 429 account_partial).
    assert_eq!(mock.lock().unwrap().arc_cancel_all_hits, 0);

    // Periodic portfolio StrategySnapshot reports live equity, daily_loss & defense_regime.
    let ok_snap = crate::runtime::runners::arcus_xyz::portfolio_state::build_portfolio_snapshot(
        &shared, 100.0, &slots, true, true, false,
    );
    assert_eq!(ok_snap.defense_regime, Some("normal"));
    assert!((ok_snap.equity - shared.session_eq).abs() < 1e-9);
    assert_eq!(ok_snap.exchange_position, 0.0);
    assert!(ok_snap.daily_loss.is_some());
    let deg_snap = crate::runtime::runners::arcus_xyz::portfolio_state::build_portfolio_snapshot(
        &shared, 100.0, &slots, true, false, false,
    );
    assert_eq!(deg_snap.defense_regime, Some("reduce_only"));
    let halt_snap = crate::runtime::runners::arcus_xyz::portfolio_state::build_portfolio_snapshot(
        &shared, 100.0, &slots, true, true, true,
    );
    assert_eq!(halt_snap.defense_regime, Some("halt"));

    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}
