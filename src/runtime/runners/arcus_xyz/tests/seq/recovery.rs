use super::*;
#[tokio::test]
async fn confirmed_followup_needs_fresh_books_for_hedging_and_none_for_zero_fill() {
    use crate::runtime::runners::arcus_xyz::live_exec_seq_recovery::{
        SequentialRecovery, plan_verified_followup,
    };
    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &example_cfg(),
        Arc::clone(&mock),
        d("100.09"),
        d("100.1"),
        d("102"),
        d("102.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_recovery_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, _, mut v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("100.09"),
        d("100.1"),
        d("102"),
        d("102.1"),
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
    let plan = LegOrderPlan {
        first_leg: BasisVenue::Arcus,
        hedge_leg: BasisVenue::Hyperliquid,
        first_leg_is_buy: true,
        hedge_leg_is_buy: false,
        hedge_fee_bps: 4.5,
        avoided_arcus_taker_on_hedge: true,
        rationale: "test".into(),
    };
    let start = || SequentialRecovery::new(clock.now_monotonic_ns().0);
    let positive = plan_verified_followup(
        &ctx,
        None,
        &v,
        &plan,
        false,
        d("0.5"),
        d("100.1"),
        &mut start(),
    )
    .await
    .unwrap();
    assert!(
        matches!(positive,SequentialLeg2Decision::DispatchBoundedHedge {qty,..} if qty==d("0.5"))
    );
    mock.lock().unwrap().stale_public_hedge = true;
    let protected = plan_verified_followup(
        &ctx,
        None,
        &v,
        &plan,
        false,
        d("0.5"),
        d("100.1"),
        &mut start(),
    )
    .await
    .unwrap();
    assert!(
        matches!(protected,SequentialLeg2Decision::AbortAndFlattenLeg1 {flatten_venue:BasisVenue::Arcus,flatten_is_buy:false,qty,..} if qty==d("0.5"))
    );
    mock.lock().unwrap().stale_public_book = true;
    v.arc.source_ms = 0; // No usable prior first-leg quote either.
    let refused = plan_verified_followup(
        &ctx,
        None,
        &v,
        &plan,
        false,
        d("0.5"),
        d("100.1"),
        &mut start(),
    )
    .await
    .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("no valid sequential recovery book")
    );
    // With both REST feeds stale, only the current shared-memory quotes can authorize a hedge.
    let mut shm_cfg = cfg.clone();
    shm_cfg.shm_book_feed.enabled = true;
    shm_cfg.shm_book_feed.symbol_id = 0;
    shm_cfg.shm_book_feed.arcus_exchange_id = 7;
    shm_cfg.shm_book_feed.hl_exchange_id = 10;
    shm_cfg.shm_book_feed.bbo_shm_path = root.join("quotes.shm").to_string_lossy().into_owned();
    shm_cfg.shm_book_feed.depth_shm_path = root.join("no-depth.shm").to_string_lossy().into_owned();
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
    let hdr = NUM_SYMBOLS * 8;
    let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
    buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
    let stamp = clock.now_unix_ns();
    for (id, bid, ask) in [(7_u8, 100.09_f64, 100.1_f64), (10, 102.0, 102.1)] {
        let slot = &mut buf[hdr + usize::from(id) * 64..][..64];
        slot[..4].copy_from_slice(&2_u32.to_le_bytes());
        slot[4] = 1;
        slot[5] = id;
        slot[8..16].copy_from_slice(&stamp.to_le_bytes());
        for (offset, value) in [(16, bid), (24, 5.0), (32, ask), (40, 5.0)] {
            slot[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        slot[48..56].copy_from_slice(&stamp.to_le_bytes());
    }
    fs::write(&shm_cfg.shm_book_feed.bbo_shm_path, buf).unwrap();
    let mut shm =
        crate::runtime::runners::arcus_xyz::venues::ShmBookFeed::try_open(&shm_cfg).unwrap();
    let via_shm = plan_verified_followup(
        &ctx,
        Some(&mut shm),
        &v,
        &plan,
        false,
        d("0.5"),
        d("100.1"),
        &mut start(),
    )
    .await
    .unwrap();
    assert!(matches!(
        via_shm,
        SequentialLeg2Decision::DispatchBoundedHedge { .. }
    ));
    arc_srv.abort();
    hl_srv.abort();
    let zero = plan_verified_followup(
        &ctx,
        None,
        &v,
        &plan,
        false,
        Decimal::ZERO,
        d("100.1"),
        &mut start(),
    )
    .await
    .unwrap();
    assert_eq!(zero, SequentialLeg2Decision::SkipHedgeZeroFirstFill);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn w6_7_sequential_hl_first_aborts_and_flattens_leg1_and_reconciles() {
    check_hl_first_unwind(false).await;
}

#[tokio::test]
async fn expired_unwind_quote_while_hl_signer_is_busy_keeps_confirmed_position_unresolved() {
    check_hl_first_unwind(true).await;
}

async fn hold_hl_signer(trading: &HyperliquidTrading) -> ! {
    use crate::exchanges::hyperliquid::{CancelAction, CancelWire};
    let action = CancelAction::new(vec![CancelWire { a: 100_000, o: 1 }]).unwrap();
    // A local, unsent synthetic request holds the same nonce lane as real signing.
    let _held = trading.sign_cancel_ws_op(&action).await.unwrap();
    std::future::pending().await
}

async fn check_hl_first_unwind(block_unwind_signer: bool) {
    let filled = Arc::new(tokio::sync::Notify::new());
    let mock = Arc::new(Mutex::new(MockVenueState {
        hl_order_arrived: Some(Arc::clone(&filled)),
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("104.9"),
        d("105.0"),
        d("100.0"),
        d("100.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_w6_7_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.01"),
    );
    if block_unwind_signer {
        cfg.max_hl_book_age_ms = 100;
        cfg.oneleg_recovery.max_recovery_window_ms = 1_500;
    }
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
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "w6-7-hl-first-abort".into(),
        kind: "enter_pair",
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
            hedge_fee_bps: 4.5,
            avoided_arcus_taker_on_hedge: false,
            rationale: "test_hl_first".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00045,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };
    assert!(matches!(
        plan_sequential_leg2(&cfg, &meta.leg_plan, meta.q, d("100.0"), &v.arc, &v.hl, 0),
        SequentialLeg2Decision::DispatchBoundedHedge { .. }
    ));
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };

    let execute = execute_sequential_hl_first(&ctx, &mut state, &v, &meta, &probe);
    let result = tokio::select! {
        result = tokio::time::timeout(std::time::Duration::from_secs(3), execute) => result.unwrap(),
        _ = async {
            filled.notified().await;
            hold_hl_signer(&handles.hl_trading).await
        }, if block_unwind_signer => unreachable!(),
    };
    if block_unwind_signer {
        let err = result
            .err()
            .expect("the protection quote should expire before signing");
        assert!(err.is::<crate::runtime::runners::arcus_xyz::live_exec_seq_recovery::UnsentFollowupExpired>());
        let g = mock.lock().unwrap();
        assert!(g.arc_placed.is_empty());
        assert_eq!(g.hl_placed, vec![(false, false, d("0.5"))]);
        assert_eq!(g.hl_pos, d("-0.5"));
        assert_eq!(journal.unresolved_count(), 1);
    } else {
        let step = result.expect("w6-7 hl_first abort-and-flatten must converge");
        assert!(matches!(step, DispatchLoopStep::Continue));
        assert_eq!(state.engine.inv_xyz(), Decimal::ZERO);
        assert_eq!(state.engine.inv_arc(), Decimal::ZERO);
        assert_eq!(state.basis.arc.position(), Decimal::ZERO);
        let g = mock.lock().unwrap();
        assert_eq!(g.arc_placed.len(), 0, "Leg 2 Arcus hedge must be aborted");
        assert_eq!(
            g.hl_placed,
            vec![(false, false, d("0.5")), (true, true, d("0.5"))],
            "Leg 1 HL sell + reduce-only HL buy flatten must execute"
        );
    }
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn w6_6_sequential_arcus_first_abort_flatten_reconciles_without_pos_delta_deadlock() {
    check_arcus_first_unwind(ArcusFirstFault::MarketMove).await;
}

#[tokio::test]
async fn sequential_recovery_budget_includes_terminal_propagation() {
    check_arcus_first_unwind(ArcusFirstFault::LateProof).await;
}

#[tokio::test]
async fn blocked_hl_signer_expires_hedge_quote_and_only_unwinds_on_arcus() {
    check_arcus_first_unwind(ArcusFirstFault::BusyHedgeSigner).await;
}

#[tokio::test]
async fn timed_out_first_venue_protection_refresh_retains_only_the_confirmed_position() {
    check_arcus_first_unwind(ArcusFirstFault::ProtectionRefreshTimeout).await;
}

#[derive(Clone, Copy, PartialEq)]
enum ArcusFirstFault {
    MarketMove,
    LateProof,
    BusyHedgeSigner,
    ProtectionRefreshTimeout,
}

async fn check_arcus_first_unwind(fault: ArcusFirstFault) {
    let delay_proof = matches!(
        fault,
        ArcusFirstFault::LateProof | ArcusFirstFault::ProtectionRefreshTimeout
    );
    let favorable = fault != ArcusFirstFault::MarketMove;
    let mock = Arc::new(Mutex::new(MockVenueState {
        delay_first_fill_page: delay_proof,
        stall_arc_book: fault == ArcusFirstFault::ProtectionRefreshTimeout,
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("100.09"),
        d("100.1"),
        if favorable { d("102.0") } else { d("95.0") },
        if favorable { d("102.1") } else { d("95.1") },
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_w6_6_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("100.09"),
        d("100.1"),
        d("102.0"),
        d("102.1"),
    );
    if fault == ArcusFirstFault::BusyHedgeSigner {
        cfg.max_hl_book_age_ms = 100;
        cfg.oneleg_recovery.max_recovery_window_ms = 1500;
    }
    if delay_proof {
        cfg.oneleg_recovery.max_recovery_window_ms = 5;
        cfg.max_arcus_book_age_ms = 80;
        cfg.max_hl_book_age_ms = 5_000;
    }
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
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "w6-6-arcus-first-abort".into(),
        kind: "enter_pair",
        arc_px: d("100.2"),
        arc_side: ArcusSide::Buy,
        arc_touch: d("100.1"),
        hl_touch: d("102.0"),
        xyz_limit_px: d("101.9"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Arcus,
            hedge_leg: BasisVenue::Hyperliquid,
            first_leg_is_buy: true,
            hedge_leg_is_buy: false,
            hedge_fee_bps: 4.5,
            avoided_arcus_taker_on_hedge: true,
            rationale: "test_arcus_first".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00045,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };
    assert!(matches!(
        plan_sequential_leg2(&cfg, &meta.leg_plan, meta.q, d("100.1"), &v.arc, &v.hl, 0),
        SequentialLeg2Decision::DispatchBoundedHedge { .. }
    ));
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };

    let execute = execute_sequential_arcus_first(&ctx, &mut state, &v, &meta, &probe);
    let result = tokio::select! {
        result = tokio::time::timeout(std::time::Duration::from_secs(2), execute) => result.unwrap(),
        _ = hold_hl_signer(&handles.hl_trading), if fault == ArcusFirstFault::BusyHedgeSigner => unreachable!(),
    };
    if delay_proof {
        let g = mock.lock().unwrap();
        assert_eq!(
            g.reads_at_unwind
                .unwrap_or((g.arc_book_reads, g.hl_book_reads)),
            (1, 0),
            "expired hedge may only refresh its exposed venue once"
        );
    }
    if fault == ArcusFirstFault::ProtectionRefreshTimeout {
        assert!(
            result
                .err()
                .expect("missing protection quote")
                .to_string()
                .contains("no valid sequential recovery book")
        );
        let g = mock.lock().unwrap();
        assert_eq!(g.arc_placed, vec![(true, false, d("0.5"))]);
        assert!(g.hl_placed.is_empty());
        assert_eq!(g.arc_pos, d("0.5"));
        assert_eq!(journal.unresolved_count(), 1);
    } else {
        let step = result.expect("Arcus unwind must reconcile");
        assert!(matches!(step, DispatchLoopStep::Continue));
        assert_eq!(state.engine.inv_arc(), Decimal::ZERO);
        assert_eq!(state.basis.arc.position(), Decimal::ZERO);
        assert_eq!(state.engine.inv_xyz(), Decimal::ZERO);
        let g = mock.lock().unwrap();
        assert_eq!(g.hl_placed.len(), 0, "Leg 2 HL hedge must be aborted");
        assert_eq!(
            g.arc_placed,
            vec![(true, false, d("0.5")), (false, true, d("0.5"))],
            "Leg 1 Arcus buy + reduce-only Arcus sell flatten must execute"
        );
    }
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn expired_hedge_deadline_never_reuses_pre_leg1_quote_without_protection_refresh() {
    use crate::runtime::runners::arcus_xyz::live_exec_seq_recovery::{
        SequentialRecovery, plan_verified_followup,
    };
    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &example_cfg(),
        Arc::clone(&mock),
        d("100.09"),
        d("100.1"),
        d("102"),
        d("102.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_prerefresh_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, _, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("100.09"),
        d("100.1"),
        d("102"),
        d("102.1"),
    );
    // Keep pre-Leg-1 HL quote well within max_hl_book_age_ms (5000ms), while expiring recovery.
    cfg.max_hl_book_age_ms = 5_000;
    cfg.oneleg_recovery.max_recovery_window_ms = 1;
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
    let plan = LegOrderPlan {
        first_leg: BasisVenue::Hyperliquid,
        hedge_leg: BasisVenue::Arcus,
        first_leg_is_buy: true,
        hedge_leg_is_buy: false,
        hedge_fee_bps: 2.25,
        avoided_arcus_taker_on_hedge: false,
        rationale: "test_hl_first".into(),
    };
    let mut rec = SequentialRecovery::new(clock.now_monotonic_ns().0.saturating_sub(2_000_000));
    let before_reads = mock.lock().unwrap().hl_book_reads;
    let decision =
        plan_verified_followup(&ctx, None, &v, &plan, false, d("0.5"), d("102.1"), &mut rec)
            .await
            .unwrap();
    let after_reads = mock.lock().unwrap().hl_book_reads;
    assert!(matches!(
        decision,
        SequentialLeg2Decision::AbortAndFlattenLeg1 {
            flatten_venue: BasisVenue::Hyperliquid,
            ..
        }
    ));
    assert_eq!(
        after_reads,
        before_reads + 1,
        "expired recovery must refresh HL protection book instead of reusing pre-Leg-1 quote"
    );
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn seq_and_pair_typestate_exposure_is_unclamped_and_values_at_ref_touch() {
    use crate::execution::PreTradeRiskPipeline;
    use crate::runtime::runners::arcus_xyz::live_exec::reserve_and_journal_xyz_intent;
    use crate::runtime::runners::arcus_xyz::live_exec_pair::execute_concurrent_pair;
    use crate::runtime::runners::arcus_xyz::live_exec_seq_helpers::build_seq_typestate_order;

    let mock = Arc::new(Mutex::new(MockVenueState::default()));
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &example_cfg(),
        Arc::clone(&mock),
        d("199.9"),
        d("200.0"),
        d("200.0"),
        d("200.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("p02_unclamped_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("199.9"),
        d("200.0"),
        d("200.0"),
        d("200.1"),
    );
    cfg.clip_usd = 1_000.0;
    cfg.max_notional_usd = 1_000.0;
    cfg.canary_max_order_usd = 1_000.0;
    cfg.canary_max_total_notional_usd = 1_000.0;
    state.risk_pipeline = PreTradeRiskPipeline::new(150.0).unwrap();
    // Deliberately tiny dynamic cap to verify build_seq_typestate_order NEVER clamps to it!
    state.dynamic_max_notional_usd = 50.0;
    let clock = SystemClock;
    let ctx = LiveStaticCtx {
        pegs: tokio::sync::watch::channel(Default::default()).1,
        handles: &handles,
        cfg: &cfg,
        journal: &journal,
        exposure_ledger: default_live_exposure_ledger(),
        telemetry: None,
        session_start_equity: 1_000.0,
        gateway: &gateway,
        clock: &clock,
        shutdown_done: std::sync::atomic::AtomicBool::new(false),
    };
    let meta = PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        q: d("1.0"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "p02-unclamped".into(),
        kind: "enter_pair",
        arc_px: d("20.0"),
        arc_side: ArcusSide::Buy,
        arc_touch: d("200.0"),
        hl_touch: d("200.0"),
        xyz_limit_px: d("20.0"),
        leg_plan: LegOrderPlan {
            first_leg: BasisVenue::Arcus,
            hedge_leg: BasisVenue::Hyperliquid,
            first_leg_is_buy: true,
            hedge_leg_is_buy: false,
            hedge_fee_bps: 4.5,
            avoided_arcus_taker_on_hedge: false,
            rationale: "p02_test".into(),
        },
        arcus_fee_rate: 0.000225,
        hl_fee_rate: 0.00045,
        eval_now_ms: v.sampled_ms,
        lease_ok: true,
    };

    // 1. Sequential leg1: fat-finger limit $1 with $200 touch => true $200 exposure (unclamped
    //    despite dynamic_max_notional_usd = $50), blocked by $150 PreTradeRiskPipeline cap.
    let seq_order = build_seq_typestate_order(&ctx, &state, &meta, true, d("1.0"), v.sampled_ms);
    assert!((seq_order.projected_exposure_usd - 200.0).abs() < 1e-6);
    let seq_err = reserve_and_journal_xyz_intent(&ctx, &mut state, seq_order).unwrap_err();
    assert!(
        seq_err.to_string().contains("ExposureCapExceeded"),
        "expected ExposureCapExceeded, got: {seq_err:#}"
    );

    // 2. Concurrent pair: raise dynamic_max_notional_usd above $200 so dynamic cap passes;
    //    PreTradeRiskPipeline ($150 cap) must still see true unclamped $200 exposure and block!
    state.dynamic_max_notional_usd = 500.0;
    let latch = crate::runtime::app_harness::ShutdownLatch::new();
    let sig = Arc::new(Mutex::new("SIGINT"));
    let probe = ShutdownSignalProbe {
        latch: &latch,
        signal_name: &sig,
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };
    let Err(pair_err) = execute_concurrent_pair(&ctx, &mut state, &v, &meta, &probe).await else {
        panic!("expected ExposureCapExceeded in concurrent pair");
    };
    assert!(
        pair_err.to_string().contains("ExposureCapExceeded"),
        "expected ExposureCapExceeded in concurrent pair, got: {pair_err:#}"
    );

    // 3. ReduceOnlyExit stays exempt even with $200 unclamped exposure > $150 cap.
    let mut exit_meta = meta;
    exit_meta.reduce_only = true;
    exit_meta.arc_cid = journal.next_arcus_client_order_id().unwrap().to_string();
    let exit_order =
        build_seq_typestate_order(&ctx, &state, &exit_meta, true, d("1.0"), v.sampled_ms);
    assert!((exit_order.projected_exposure_usd - 200.0).abs() < 1e-6);
    let journaled = reserve_and_journal_xyz_intent(&ctx, &mut state, exit_order)
        .expect("ReduceOnlyExit must stay exempt from exposure cap");
    let _ = journaled.rollback("test_done");

    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn zero_fill_hl_leg1_avoids_redundant_reconcile_and_meta_asset_ctxs_weight() {
    let mock = Arc::new(Mutex::new(MockVenueState {
        hl_reject_ioc: true,
        ..Default::default()
    }));
    let cfg_ref = example_cfg();
    let (arc_url, arc_srv, hl_url, hl_srv) = spawn_test_servers(
        &cfg_ref,
        Arc::clone(&mock),
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.1"),
    )
    .await;
    let root = std::env::temp_dir().join(format!("seq_zero_fill_{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.1"),
    );
    let orig_refresh_mono = 123_456_789_u64;
    state.cached_account = Some((v.account.clone(), orig_refresh_mono));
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
        q: d("0.5"),
        arc_cid: journal.next_arcus_client_order_id().unwrap().to_string(),
        hl_cloid: format!("0x{}", uuid::Uuid::new_v4().simple()),
        intent_id: "zero-fill-weight-check".into(),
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
            rationale: "test_zero_fill".into(),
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
        .expect("zero-fill HL Leg 1 must reconcile cleanly");
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(journal.unresolved_count(), 0);
    // Cached account must retain hl_market/oracle & original meta refresh timer.
    let (cached, refreshed_mono) = state
        .cached_account
        .as_ref()
        .expect("cached_account must be preserved");
    assert_eq!(*refreshed_mono, orig_refresh_mono);
    assert!(cached.hl_market.is_some());
    assert!(cached.hl_oracle_px.is_some());
    let g = mock.lock().unwrap();
    assert!(g.arc_placed.is_empty());
    assert_eq!(
        g.hl_info_counts
            .get("metaAndAssetCtxs")
            .copied()
            .unwrap_or(0),
        0,
        "zero-fill reconcile must NOT call weight-20 metaAndAssetCtxs"
    );
    assert_eq!(
        g.hl_info_counts.get("l2Book").copied().unwrap_or(0),
        0,
        "zero-fill finalize must NOT call HL l2Book"
    );
    assert_eq!(
        g.hl_info_counts.get("orderStatus").copied().unwrap_or(0),
        1,
        "zero-fill must verify orderStatus exactly once (reusing preverified Leg 1 proof)"
    );
    assert_eq!(
        g.hl_info_counts.get("openOrders").copied().unwrap_or(0),
        1,
        "zero-fill must verify openOrders exactly once"
    );
    assert_eq!(
        g.hl_info_counts
            .get("clearinghouseState")
            .copied()
            .unwrap_or(0),
        2,
        "zero-fill must query core+dex clearinghouseState exactly once (2 calls = 4 weight)"
    );
    arc_srv.abort();
    hl_srv.abort();
    let _ = fs::remove_dir_all(&root);
}
