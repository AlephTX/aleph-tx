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
