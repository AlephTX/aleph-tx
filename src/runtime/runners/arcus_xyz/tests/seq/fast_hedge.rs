use super::*;

/// Proves that a synchronous HL `FilledAck` dispatches Arcus Leg-2 immediately without
/// blocking on HL `/info` `orderStatus` indexing, AND that `order_by_oid` fallback resolves
/// the HL terminal proof when `orderStatus(cloid)` lags (`unknownOid`).
#[tokio::test]
async fn filled_ack_hedges_arcus_before_hl_reconcile_and_uses_oid_fallback() {
    check_reconciled_fast_hedge(false).await;
}

#[tokio::test]
async fn portfolio_slot_publishes_only_the_reconciled_hedge_fill() {
    check_reconciled_fast_hedge(true).await;
}

async fn check_reconciled_fast_hedge(portfolio: bool) {
    use crate::runtime::runners::arcus_xyz::portfolio_live::portfolio_session_header;
    use crate::telemetry_sink::{SessionInfo, TelemetrySink};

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
    let session = SessionInfo {
        session_id: "fast-hedge".into(),
        network: "testnet".into(),
        exchange: if portfolio {
            "arcus_xyz_portfolio"
        } else {
            "arcus_xyz_basis"
        }
        .into(),
        symbol: cfg.arcus_symbol.clone(),
        market_id: 0,
        account: 0,
        hedge_account: None,
    };
    let sink = if portfolio {
        TelemetrySink::open_record(
            &root,
            &session.session_id,
            &portfolio_session_header(&session),
        )
    } else {
        TelemetrySink::open(&root, &session)
    }
    .expect("open synthetic telemetry");
    let clock = SystemClock;
    let ctx = LiveStaticCtx {
        pegs: tokio::sync::watch::channel(Default::default()).1,
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: Some(&sink),
        session_start_equity: 1000.0,
        gateway: &gateway,
        clock: &clock,
        shutdown_done: std::sync::atomic::AtomicBool::new(false),
        defer_shutdown_to_portfolio: portfolio.then(|| Mutex::new(None)),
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
    assert_eq!(ctx.session_telemetry().is_none(), portfolio);
    sink.stopped()
        .await
        .expect("coordinator can drain the sink");
    let events: Vec<Value> = fs::read_to_string(root.join("fast-hedge.jsonl"))
        .expect("read synthetic telemetry")
        .lines()
        .map(|line| serde_json::from_str(line).expect("telemetry JSON"))
        .collect();
    let kinds: Vec<_> = events
        .iter()
        .map(|e| e["type"].as_str().expect("record type"))
        .collect();
    if portfolio {
        assert_eq!(kinds, ["session", "hedge_fill", "stopped"]);
        assert_eq!(events[0]["snapshot_scope"], "portfolio");
    } else {
        assert_eq!(kinds, ["session", "hedge_fill", "snapshot", "stopped"]);
        assert!(events[0].get("snapshot_scope").is_none());
        assert_eq!(events[2]["exchange_position"], 0.5);
        assert_eq!(events[2]["confirmed_position"], 0.0);
    }
    assert_eq!(events[0]["exchange"], session.exchange);
    assert!(events[0]["ts_ms"].is_u64());
    assert!(events[0]["git_commit"].is_string());
    assert!(events[0]["build_profile"].is_string());
    assert_eq!(events[1]["position_after"], -0.5);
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
    let (mut cfg, handles, journal, gateway, mut state, mut v) = setup_test_env(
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
        defer_shutdown_to_portfolio: None,
    };
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };
    let make_exit_meta = |timed_out: bool, suffix: &str, eval_now_ms: u64| PairOrderMeta {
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
        eval_now_ms,
        lease_ok: true,
    };

    // 1. Non-timed-out exit: clamped to <= arc_touch * (1 + 2bp) = 86.407..., strictly < 86.47.
    refresh_valuation_clock(&mut v);
    let meta_bounded = make_exit_meta(false, "normal", v.sampled_ms);
    execute_sequential_hl_first(&ctx, &mut state, &v, &meta_bounded, &probe)
        .await
        .unwrap();
    let bounded_px = mock
        .lock()
        .unwrap()
        .hl_last_limit_px
        .expect("non-timed-out exit must dispatch HL order");
    assert_eq!(mock.lock().unwrap().hl_placed.len(), 1);
    assert!(
        bounded_px <= d("86.41") && bounded_px >= d("86.39"),
        "non-timed-out exit must clamp HL buy near arc_touch (got {bounded_px})"
    );

    // 2. Timed-out exit: keeps full static 12 bp slippage_bps limit (86.47).
    mock.lock().unwrap().hl_last_limit_px = None;
    refresh_valuation_clock(&mut v);
    let meta_timeout = make_exit_meta(true, "timeout", v.sampled_ms);
    execute_sequential_hl_first(&ctx, &mut state, &v, &meta_timeout, &probe)
        .await
        .unwrap();
    let timeout_px = mock
        .lock()
        .unwrap()
        .hl_last_limit_px
        .expect("timed-out exit must dispatch HL order");
    assert_eq!(mock.lock().unwrap().hl_placed.len(), 2);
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
            unattributed_arcus_positions: Default::default(),
            verified_recovery_clients: Default::default(),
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

    // Seed Arcus order budget 1 strike below halt so we prove DMS recovery resets the streak
    // via `order_budget.record_success("arcus")` and clears `arcus_order_rate_limited`.
    let max_rl = cfg.order_budget.max_consecutive_rate_limits_before_halt;
    assert!(max_rl >= 2);
    for _ in 0..(max_rl - 1) {
        assert!(
            !shared
                .order_budget
                .record_rate_limit(clock.now_unix_ms(), "arcus", None)
                .unwrap()
        );
    }
    shared.arcus_order_rate_limited = true;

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
    assert!(!shared.arcus_order_rate_limited);
    assert!(
        !shared
            .order_budget
            .record_rate_limit(clock.now_unix_ms(), "arcus", None)
            .unwrap(),
        "DMS recovery must reset consecutive Arcus rate-limit streak before halting"
    );
    assert!(!shared.order_budget.is_any_halted());
    // Also verify direct renewal (`Ok(())`) resets the streak after re-priming near halt.
    for _ in 0..(max_rl - 2) {
        assert!(
            !shared
                .order_budget
                .record_rate_limit(clock.now_unix_ms(), "arcus", None)
                .unwrap()
        );
    }
    shared.arcus_order_rate_limited = true;
    shared.dms_supervisor = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: 0,
        market_id: None,
        policy: cfg.dms_preset.policy(),
        max_daily_fires: 5,
        today_utc_day: today,
    })
    .unwrap();
    let direct_renew =
        maintain_portfolio_cancel_lease(&p_cfg, &handles, &slots, &mut shared, &mut mids, &clock)
            .await
            .expect("direct DMS renewal must succeed once /v1/scheduleCancel is healthy");
    assert!(direct_renew.is_none());
    assert!(!shared.arcus_order_rate_limited);
    assert!(
        !shared
            .order_budget
            .record_rate_limit(clock.now_unix_ms(), "arcus", None)
            .unwrap(),
        "direct DMS renewal must reset consecutive Arcus rate-limit streak before halting"
    );
    assert!(!shared.order_budget.is_any_halted());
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

    // Unchosen portfolio slots that evaluated an entry/exit must release `in_flight`
    // immediately so tie-breaks or portfolio notional caps never permanently deadlock them.
    let mut slots = slots;
    let mut cfg_b = cfg.clone();
    cfg_b.persist_ms = 0;
    cfg_b.entry_bp = 5.0;
    cfg_b.max_entry_bp = 100.0;
    cfg_b.arcus_entry_fee_bps = 0.0;
    cfg_b.arcus_exit_fee_bps = 0.0;
    cfg_b.hl_entry_fee_bps = 0.0;
    cfg_b.hl_exit_fee_bps = 0.0;
    cfg_b.fee_rebate_bps = 0.0;
    let mut eng_a =
        crate::strategy::arcus_xyz_basis::ArcusXyzBasisEngine::new(cfg_b.clone()).unwrap();
    let mut eng_b =
        crate::strategy::arcus_xyz_basis::ArcusXyzBasisEngine::new(cfg_b.clone()).unwrap();
    let now_ms = clock.now_unix_ms();
    eng_a.reconcile_positions(
        Decimal::ZERO,
        Decimal::ZERO,
        now_ms - 10,
        now_ms - 10,
        now_ms - 10,
    );
    eng_b.reconcile_positions(
        Decimal::ZERO,
        Decimal::ZERO,
        now_ms - 10,
        now_ms - 10,
        now_ms - 10,
    );
    let arc_snap = crate::strategy::arcus_xyz_basis::ArcusBookSnapshot {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: d("99.90"),
        bid_sz: d("10"),
        ask_px: d("99.95"),
        ask_sz: d("10"),
    };
    let hl_book = crate::exchanges::hyperliquid::ValidatedBook::from_bbo(
        crate::exchanges::hyperliquid::BestBidAsk {
            coin: cfg_b.hl_coin.clone(),
            bid: d("100.10"),
            bid_size: d("10"),
            ask: d("100.15"),
            ask_size: d("10"),
            timestamp_ms: now_ms,
        },
    );
    let dl = crate::daily_loss::DailyLossGuard::open(None, 0.05, 1000.0, today).unwrap();
    let input = crate::strategy::arcus_xyz_basis::ArcusXyzBooksInput {
        now_ms,
        arc: &arc_snap,
        xyz: &hl_book,
        xyz_rx_ms: now_ms,
        daily_loss: &dl,
        cancel_lease_ok: true,
        reference_oracle_px: None,
        regime: crate::strategy::kalman_basis::SessionRegime::UsRth,
    };
    let act_a = eng_a.on_books_with_context(input, Default::default());
    let act_b = eng_b.on_books_with_context(input, Default::default());
    assert!(
        matches!(
            act_a,
            crate::strategy::arcus_xyz_basis::BasisAction::EnterPairIoc { .. }
        ),
        "expected EnterPairIoc for slot A, got {act_a:?}"
    );
    assert!(
        matches!(
            act_b,
            crate::strategy::arcus_xyz_basis::BasisAction::EnterPairIoc { .. }
        ),
        "expected EnterPairIoc for slot B, got {act_b:?}"
    );
    assert!(eng_a.in_flight() && eng_b.in_flight());
    slots[0].engine = eng_a;
    slots.push(PortfolioSlot {
        cfg: cfg_b.clone(),
        arc_market: handles.arc_market.clone(),
        hl_market: handles.hl_market.clone(),
        shm_feed: None,
        engine: eng_b,
        corp_tracker:
            crate::runtime::runners::arcus_xyz::corporate_actions::CorporateActionTracker::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1",
                &cfg_b,
            ),
        last_arc_snap: None,
        pending_markouts: VecDeque::new(),
    });
    crate::runtime::runners::arcus_xyz::portfolio_state::release_unchosen_in_flight(
        &mut slots,
        Some(1),
    );
    assert!(
        !slots[0].engine.in_flight(),
        "unchosen slot must clear in_flight"
    );
    assert!(
        slots[1].engine.in_flight(),
        "chosen slot stays in_flight for dispatch"
    );
    crate::runtime::runners::arcus_xyz::portfolio_state::release_unchosen_in_flight(
        &mut slots, None,
    );
    assert!(
        !slots[1].engine.in_flight(),
        "cap-blocked slot must clear in_flight"
    );

    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn portfolio_heartbeat_tracker_records_peak_edge_holds_and_resets() {
    use crate::runtime::runners::arcus_xyz::portfolio_state::PortfolioHeartbeatTracker;
    use crate::strategy::arcus_xyz_basis::BasisAction;

    let mut tr = PortfolioHeartbeatTracker::default();
    tr.record_tick();
    tr.record_slot_eval(
        "MU-USD",
        Decimal::new(10005, 2),
        Decimal::new(10007, 2),
        Decimal::new(10000, 2),
        Decimal::new(10002, 2),
        &BasisAction::Hold {
            reason: "below_entry",
        },
    );
    tr.record_slot_eval(
        "SNDK-USD",
        Decimal::new(10015, 2),
        Decimal::new(10017, 2),
        Decimal::new(10000, 2),
        Decimal::new(10002, 2),
        &BasisAction::Hold {
            reason: "persist_waiting",
        },
    );
    tr.record_shm_miss();
    tr.record_dispatch();
    tr.record_open_slot(
        "NBIS-USD",
        Decimal::new(23, 2),
        Decimal::new(8640, 2),
        Decimal::new(8642, 2),
        Decimal::new(8636, 2),
        Decimal::new(8638, 2),
    );
    let s = tr.drain_summary();
    assert_eq!(s.ticks, 1);
    assert_eq!(s.dispatches, 1);
    assert_eq!(s.best_edge_sym, "SNDK");
    assert!(s.best_edge_bps > 12.0 && s.best_edge_bps < 14.0);
    assert!((s.shm_ok_pct - 66.7).abs() < 0.2);
    assert!(s.edges.contains("MU:") && s.edges.contains("SNDK:"));
    assert!(s.open_pos.contains("NBIS:+0.23(+2.3bp)"));
    assert!(s.holds.contains("below_entry:1") && s.holds.contains("persist_waiting:1"));
    let empty = tr.drain_summary();
    assert_eq!(empty.ticks, 0);
    assert_eq!(empty.best_edge_sym, "none");
    assert_eq!(empty.open_pos, "none");
    assert!(empty.holds.is_empty());
}

#[test]
fn fallback_open_notional_preserves_cap_on_transient_shm_miss() {
    use crate::runtime::runners::arcus_xyz::portfolio_state::fallback_open_notional_usd;
    use crate::strategy::arcus_xyz_basis::ArcusBookSnapshot;

    let last = ArcusBookSnapshot {
        bid_px: Decimal::new(32500, 2),
        bid_sz: Decimal::ONE,
        ask_px: Decimal::new(32520, 2),
        ask_sz: Decimal::ONE,
        source_ms: 1000,
        receipt_ms: 1000,
    };
    let from_last = fallback_open_notional_usd(Decimal::new(1, 1), Some(&last), None, 40.0);
    assert!((from_last - 32.51).abs() < 1e-6);
    let from_oracle =
        fallback_open_notional_usd(Decimal::new(1, 1), None, Some(Decimal::new(32000, 2)), 40.0);
    assert!((from_oracle - 32.0).abs() < 1e-6);
    let conservative = fallback_open_notional_usd(Decimal::new(1, 1), None, None, 40.0);
    assert!((conservative - 40.0).abs() < 1e-6);
    assert_eq!(
        fallback_open_notional_usd(Decimal::ZERO, Some(&last), None, 40.0),
        0.0
    );
}

#[test]
fn portfolio_selector_prioritizes_exits_and_highest_surplus_entry_within_cap() {
    use crate::runtime::runners::arcus_xyz::portfolio_state::{
        PortfolioSlotEval, select_best_portfolio_action,
    };
    use crate::strategy::arcus_xyz_basis::BasisAction;

    let a0 = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::ONE,
        xyz_limit_px: Decimal::ONE,
        raw_edge_bp: 18.0,
        req_edge_bp: 16.3,
        brake_scale: 1.0,
    };
    let a1 = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::ONE,
        xyz_limit_px: Decimal::ONE,
        raw_edge_bp: 25.0,
        req_edge_bp: 16.3,
        brake_scale: 1.0,
    };
    let a2 = BasisAction::ExitPairIoc {
        direction_arcus_buy: false,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::ONE,
        xyz_limit_px: Decimal::ONE,
        timed_out: false,
    };
    let evals = [
        PortfolioSlotEval {
            slot_idx: 0,
            action: &a0,
            clip_usd: 20.0,
        },
        PortfolioSlotEval {
            slot_idx: 1,
            action: &a1,
            clip_usd: 20.0,
        },
        PortfolioSlotEval {
            slot_idx: 2,
            action: &a2,
            clip_usd: 20.0,
        },
    ];
    assert_eq!(select_best_portfolio_action(&evals, 40.0, 60.0), Some(2));
    let entries_only = [evals[0], evals[1]];
    assert_eq!(
        select_best_portfolio_action(&entries_only, 20.0, 60.0),
        Some(1)
    );
    assert_eq!(
        select_best_portfolio_action(&entries_only, 45.0, 60.0),
        None
    );
}

#[test]
fn portfolio_equity_basis_aggregates_sibling_arcus_pnl_without_drift() {
    use crate::runtime::runners::arcus_xyz::portfolio_state::PortfolioEquityBasis;
    use crate::strategy::arcus_xyz_basis::ArcusLegPnlTracker;

    let mut t1 = ArcusLegPnlTracker::new(Decimal::ZERO, None);
    t1.record_fill(true, Decimal::new(1, 0), Decimal::new(100, 0), 0.000225);
    let mut t2 = ArcusLegPnlTracker::new(Decimal::ZERO, None);
    t2.record_fill(true, Decimal::new(2, 0), Decimal::new(50, 0), 0.000225);
    let mut arc_trackers = BTreeMap::new();
    arc_trackers.insert(7_u16, t1);
    arc_trackers.insert(11_u16, t2);
    let basis = PortfolioEquityBasis {
        scope: "test".into(),
        allocated: 150.0,
        limit_pct: 0.033,
        initial_hl_equity: Decimal::new(50, 0),
        arc_trackers,
        unattributed_arcus_positions: Default::default(),
        verified_recovery_clients: Default::default(),
    };
    let mut mids = BTreeMap::new();
    mids.insert(7_u16, Decimal::new(102, 0));
    mids.insert(11_u16, Decimal::new(51, 0));
    assert!((basis.other_arc_pnl_usd(7, &mids).unwrap() - 1.9775).abs() < 1e-6);
    let (total, hl_delta, arc_total) = basis.total_equity(Decimal::new(4850, 2), &mids).unwrap();
    assert!((hl_delta + 1.5).abs() < 1e-6);
    assert!((arc_total - 3.955).abs() < 1e-6);
    assert!((total - 152.455).abs() < 1e-6);
}
