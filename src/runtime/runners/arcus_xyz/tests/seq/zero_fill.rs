use super::*;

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
    let (cfg, handles, journal, gateway, mut state, mut v) = setup_test_env(
        arc_url,
        hl_url,
        &root,
        d("98.9"),
        d("99.0"),
        d("100.0"),
        d("100.1"),
    );
    let orig_refresh_mono = 123_456_789_u64;
    let mut previous = v.account.clone();
    previous.hl_account_time_ms = v.sampled_ms - cfg.max_oracle_age_ms - 10;
    previous.hl_oracle_px = Some(v.mid());
    previous.hl_oracle_request_ms = Some(previous.hl_account_time_ms);
    state.cached_account = Some((previous, orig_refresh_mono));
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
    let meta = PairOrderMeta {
        direction_arcus_buy: true,
        reduce_only: false,
        timed_out: false,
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
    v.account = cached.clone();
    let entry = crate::strategy::arcus_xyz_basis::BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: d("0.5"),
        arcus_limit_px: d("99.0"),
        xyz_limit_px: d("99.9"),
        raw_edge_bp: 100.0,
        req_edge_bp: 50.0,
        brake_scale: 1.0,
    };
    let check = crate::runtime::runners::arcus_xyz::live_gates::check_oracle_gate;
    let now_ms = v.account.hl_account_time_ms;
    assert!(
        check(&ctx, &mut state, &v, &entry, now_ms, true, false)
            .await
            .unwrap(),
        "new account time must not refresh the cached market oracle"
    );
    v.account.hl_oracle_request_ms = Some(now_ms);
    assert!(
        !check(&ctx, &mut state, &v, &entry, now_ms, true, false)
            .await
            .unwrap(),
        "a separate fresh market timestamp admits the same price"
    );
    v.account.hl_oracle_request_ms = None;
    assert!(
        check(&ctx, &mut state, &v, &entry, now_ms, true, false)
            .await
            .unwrap(),
        "unknown oracle provenance blocks a new entry"
    );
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

#[test]
fn hl_classify_lookup_treats_bad_alo_px_rejected_as_terminal_zero_fill() {
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder};
    use crate::live_hedge::{IocIdentity, LookupOutcome, classify_lookup};

    let identity = IocIdentity {
        cloid: "0x0123456789abcdef0123456789abcdef",
        coin: "xyz:WDC",
        is_buy: false,
        size: d("0.062"),
        limit_price: d("317.64"),
        sent_at_ms: 1_797_290_137_926,
    };
    let mk_loc = |status: &str, sz: &str| LocatedOrder {
        order: OpenOrder {
            coin: "xyz:WDC".into(),
            side: "A".into(),
            limit_px: "317.64".into(),
            sz: sz.into(),
            oid: 634800001,
            timestamp: 1_797_290_137_926,
            cloid: Some(identity.cloid.into()),
            original_size: Some("0.062".into()),
        },
        status: status.into(),
        status_timestamp: 1_797_290_138_461,
    };
    for status in ["badAloPxRejected", "tickRejected", "oracleRejected"] {
        assert_eq!(
            classify_lookup(&identity, &mk_loc(status, "0.062")).unwrap(),
            LookupOutcome::Terminal {
                at_ms: 1_797_290_138_461,
                filled: Decimal::ZERO,
            }
        );
    }
    assert_eq!(
        classify_lookup(&identity, &mk_loc("selfTradeCanceled", "0.022")).unwrap(),
        LookupOutcome::Terminal {
            at_ms: 1_797_290_138_461,
            filled: d("0.04"),
        }
    );
    assert!(classify_lookup(&identity, &mk_loc("brandNewUnknownStatus", "0.062")).is_err());
}

#[test]
fn should_use_hl_alo_bypasses_passive_wait_on_deep_crossing_exit_edge() {
    use crate::runtime::runners::arcus_xyz::live_exec_hl_alo::should_use_hl_alo;
    use std::sync::atomic::AtomicBool;

    let root = std::env::temp_dir().join(format!("seq_alo_bypass_{}", uuid::Uuid::new_v4()));
    let (mut cfg, handles, journal, gateway, _state, mut v) = setup_test_env(
        "http://127.0.0.1:1".into(),
        "http://127.0.0.1:1".into(),
        &root,
        d("100.00"),
        d("100.01"),
        d("100.015"),
        d("100.035"),
    );
    cfg.exit_bp = 0.0;
    cfg.oneleg_recovery.hl_leg1_passive_wait_ms = 3_500;
    cfg.oneleg_recovery.hl_leg1_passive_entry_enabled = false;
    cfg.oneleg_recovery.hl_leg1_passive_exit_enabled = true;
    cfg.oneleg_recovery.hl_leg1_passive_exit_ioc_bypass_edge_bps = Some(2.5);
    assert!(cfg.validate().is_ok());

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
        shutdown_done: AtomicBool::new(false),
        defer_shutdown_to_portfolio: None,
    };
    // Selling HL (hl_is_buy=false) to close Arcus short/HL long:
    // Marginal IOC crossing edge: HL bid=100.015 vs Arcus ask=100.01 -> +0.5 bp < 2.5 bp => ALO!
    assert!(should_use_hl_alo(&ctx, &v, false, true, false));
    // Deep IOC crossing edge: HL bid=100.045 vs Arcus ask=100.01 -> +3.5 bp >= 2.5 bp => IOC bypass!
    v.hl.bbo.bid = d("100.045");
    v.hl.bbo.ask = d("100.065");
    assert!(!should_use_hl_alo(&ctx, &v, false, true, false));
    // Buying HL (hl_is_buy=true) deep convergence: HL ask=100.00 vs Arcus bid=100.035 -> +3.5 bp => IOC!
    v.arc.bid_px = d("100.035");
    v.arc.ask_px = d("100.045");
    v.hl.bbo.bid = d("99.98");
    v.hl.bbo.ask = d("100.00");
    assert!(!should_use_hl_alo(&ctx, &v, true, true, false));
    // Validation rejects NaN bypass threshold.
    let mut bad_cfg = cfg.clone();
    bad_cfg
        .oneleg_recovery
        .hl_leg1_passive_exit_ioc_bypass_edge_bps = Some(f64::NAN);
    assert!(bad_cfg.validate().is_err());
    let _ = fs::remove_dir_all(&root);
}
