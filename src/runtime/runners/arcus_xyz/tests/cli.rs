use super::example_cfg;
use crate::exchanges::arcus::{
    ArcusSigner, ArcusTrading, LimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::exchanges::hyperliquid;
use crate::execution::epoch_sidecar_path;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::runners::arcus_xyz::live_gates::evaluate_arcus_xyz_live_tail_risk;
use crate::runtime::runners::arcus_xyz::live_reconcile::{is_fatal_verify_error, prepare_pair};
use crate::runtime::runners::arcus_xyz::preflight::{
    count_scoped_open_orders, run_check, validate_flat_start,
};
use crate::runtime::runners::arcus_xyz::venues::{
    AdmitJournalCtx, KNOWN_POLL_REASONS, Valuation, VenueSnapshot, classify_poll_error,
    should_refresh_account,
};
use crate::runtime::runners::arcus_xyz::{
    Command, build_xyz_hedge_fill_record, load_config, parse_command, resolve_hl_trading_account,
    retry_with_backoff,
};
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusXyzBasisEngine, BasisJournal, BasisJournalEvent, HlSubmitOutcome,
};
use aleph_domain::{Clock, VirtualClock};
use anyhow::bail;
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn invalid_arcus_quantity_blocks_either_leg_from_dispatch() {
    let address = format!("0x{}", "11".repeat(20));
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), &address, 0).unwrap();
    let trader = ArcusTrading::new(ArcusNetwork::Testnet, signer).unwrap();
    let market: ArcusMarket =
        serde_json::from_value(json!({"marketId":1,"marketDisplayName":"SYN-USD",
        "status":"ONLINE","type":"PERPETUAL","baseAsset":"SYN","quoteAsset":"USD","tickSize":"0.01",
        "stepSize":"0.01","minOrderSize":"0.01","maxOrderSize":"10","minOrderNotional":"5"}))
        .unwrap();
    let mut hedge_prepared = false;
    let pair = prepare_pair(
        &trader,
        &market,
        LimitOrder {
            side: ArcusSide::Buy,
            quantity: 11.into(),
            price: 100.into(),
            time_in_force: ArcusTif::Ioc,
            reduce_only: false,
            client_id: "synthetic",
        },
        async {
            hedge_prepared = true;
            Ok(())
        },
    )
    .await;
    assert!(pair.is_err());
    assert!(!hedge_prepared);
}

#[test]
fn normal_start_requires_both_positions_flat() {
    for (a, h) in [(1, 0), (0, -1), (1, -1)] {
        assert!(validate_flat_start(a.into(), h.into()).is_err());
    }
    assert!(validate_flat_start(Decimal::ZERO, Decimal::ZERO).is_ok());
}

#[tokio::test]
async fn dispatch_after_slow_book_read_or_journal_delay_rechecks_every_gate() {
    let cfg = example_cfg();
    let now = 100_000;
    let clock = VirtualClock::new(now);
    let mono_ns = clock.now_monotonic_ns().0;
    let v = Valuation {
        sampled_mono_ns: mono_ns,
        sampled_ms: now,
        arc: ArcusBookSnapshot {
            source_ms: now,
            receipt_ms: now,
            bid_px: 100.into(),
            ask_px: 101.into(),
            bid_sz: Decimal::ONE,
            ask_sz: Decimal::ONE,
        },
        hl: hyperliquid::ValidatedBook::from_bbo(hyperliquid::BestBidAsk {
            coin: "xyz:SYN".into(),
            timestamp_ms: now,
            bid: 100.into(),
            ask: 101.into(),
            bid_size: Decimal::ONE,
            ask_size: Decimal::ONE,
        }),
        hl_rx: now,
        account: VenueSnapshot {
            core_time: now,
            hl_account_time_ms: now,
            hl_equity: 100.into(),
            arc_equity: 100.into(),
            arc_margin_used: Decimal::ZERO,
            hl_margin_used: Decimal::ZERO,
            hl_liq_px: None,
            hl_oracle_px: None,
            hl_oracle_request_ms: None,
            hl_market: None,
            inv_arc: Decimal::ZERO,
            inv_xyz: Decimal::ZERO,
        },
    };
    assert!(v.admits(&cfg, now, mono_ns, true, false));
    assert!(!v.admits(&cfg, now, mono_ns, false, false));
    assert!(!v.admits(&cfg, now, mono_ns + 251_000_000, true, false));
    let stop = ShutdownLatch::new();
    let (sender, response) = tokio::sync::oneshot::channel();
    let requested = stop.flag();
    tokio::spawn(async move {
        requested.store(true, Ordering::SeqCst);
        sender
            .send(v)
            .unwrap_or_else(|_| panic!("book receiver closed"));
    });
    let mut v = response.await.unwrap();
    let mut submissions = 0;
    if v.admits(&cfg, now, mono_ns, true, stop.is_triggered()) {
        submissions += 1;
    }
    assert_eq!(submissions, 0);
    let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let journal = BasisJournal::open_and_check_restart(path.clone()).unwrap();
    let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    journal
        .append(&BasisJournalEvent::SessionStart {
            network: cfg.network.clone(),
            arcus_symbol: cfg.arcus_symbol.clone(),
            hl_coin: cfg.hl_coin.clone(),
            dry_run: cfg.dry_run,
            journal_ms: now,
        })
        .unwrap();
    journal
        .append(&BasisJournalEvent::IntentOpen {
            intent_id: "delayed".into(),
            kind: "entry_pair".into(),
            arcus_client_id: None,
            hl_cloid: None,
            qty: Decimal::ONE,
            journal_ms: now,
        })
        .unwrap();
    assert!(journal.is_unresolved("delayed"));
    assert!(BasisJournal::check_clean_restart(&path).is_err());
    assert!(
        !v.admit_journaled(
            &AdmitJournalCtx {
                cfg: &cfg,
                exposure_lease: None,
                stopping: stop.is_triggered(),
                journal: &journal,
                intent_id: "delayed",
                clock: &clock,
            },
            &mut engine
        )
        .unwrap()
    );
    assert!(!journal.is_unresolved("delayed"));
    journal
        .append(&BasisJournalEvent::CleanShutdown { journal_ms: now })
        .unwrap();
    drop(journal);
    assert!(BasisJournal::open_and_check_restart(path.clone()).is_ok());
    fs::remove_file(&path).unwrap();
    let _ = fs::remove_file(epoch_sidecar_path(&path));
    v.account.hl_account_time_ms = 1;
    assert!(!v.admits(&cfg, now, mono_ns, true, false));
}

#[test]
fn cli_rejects_live_canary_without_explicit_confirmation() {
    let missing_confirm = vec![
        "--canary".into(),
        "cfg.toml".into(),
        "--env".into(),
        ".env".into(),
    ];
    assert!(parse_command(&missing_confirm).is_err());

    let confirmed = vec![
        "--canary".into(),
        "cfg.toml".into(),
        "--env".into(),
        ".env".into(),
        "--confirm-live-canary".into(),
    ];
    assert_eq!(
        parse_command(&confirmed).unwrap(),
        Command::CanaryLive {
            config: PathBuf::from("cfg.toml"),
            env_path: PathBuf::from(".env"),
        }
    );

    let probe = vec!["--probe-public".into(), "--samples".into(), "3".into()];
    assert_eq!(
        parse_command(&probe).unwrap(),
        Command::ProbePublic {
            samples: 3,
            arcus_symbol: "ANT-USD".into(),
            hl_dex: "xyz".into(),
            hl_coin: "xyz:ANT".into(),
        }
    );

    let missing_flatten_confirm = vec![
        "--portfolio-flatten-once".into(),
        "p.toml".into(),
        "--env".into(),
        ".env".into(),
    ];
    assert!(parse_command(&missing_flatten_confirm).is_err());

    let flatten_ok = vec![
        "--portfolio-flatten-once".into(),
        "p.toml".into(),
        "--env".into(),
        ".env".into(),
        "--confirm-live-canary".into(),
        "--reconcile-journal".into(),
    ];
    assert_eq!(
        parse_command(&flatten_ok).unwrap(),
        Command::PortfolioFlattenOnce {
            config: PathBuf::from("p.toml"),
            env_path: PathBuf::from(".env"),
            reconcile_journal: true,
        }
    );

    let sync_lev_ok = vec![
        "--portfolio-sync-leverage".into(),
        "p.toml".into(),
        "--env".into(),
        ".env".into(),
        "--confirm-live-canary".into(),
        "--leverage".into(),
        "2".into(),
        "--add-isolated-margin-usd".into(),
        "15".into(),
    ];
    assert_eq!(
        parse_command(&sync_lev_ok).unwrap(),
        Command::PortfolioSyncLeverage {
            config: PathBuf::from("p.toml"),
            env_path: PathBuf::from(".env"),
            leverage: 2,
            add_isolated_margin_usd: Some(15),
        }
    );
}

#[test]
fn example_profile_validates_for_check_and_blocks_live_while_dry_run() {
    let cfg = load_config(Path::new("config.arcus_xyz_basis.example.toml")).unwrap();
    assert!(cfg.dry_run);
    assert!(cfg.validate_canary_caps().is_err());
}

#[test]
fn hl_trading_account_prefers_non_empty_vault_and_falls_back_to_master() {
    let master = "0x1111111111111111111111111111111111111111";
    let vault = "0x2222222222222222222222222222222222222222";
    assert_eq!(
        resolve_hl_trading_account(master, None),
        (None, master.to_owned())
    );
    assert_eq!(
        resolve_hl_trading_account(master, Some("   ")),
        (None, master.to_owned())
    );
    assert_eq!(
        resolve_hl_trading_account(master, Some(vault)),
        (Some(vault.to_owned()), vault.to_owned())
    );
}

#[tokio::test]
async fn retry_with_backoff_recovers_after_transient_errors_and_surfaces_final_err() {
    let calls = AtomicUsize::new(0);
    let recovered = retry_with_backoff(4, 1, || {
        let attempt = calls.fetch_add(1, Ordering::SeqCst);
        async move {
            if attempt < 2 {
                bail!("transient {attempt}");
            }
            Ok(42_usize)
        }
    })
    .await
    .unwrap();
    assert_eq!(recovered, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let err_calls = AtomicUsize::new(0);
    let err = retry_with_backoff::<usize, _, _>(3, 1, || {
        let attempt = err_calls.fetch_add(1, Ordering::SeqCst);
        async move { bail!("fatal {attempt}") }
    })
    .await
    .unwrap_err();
    assert_eq!(err_calls.load(Ordering::SeqCst), 3);
    assert!(err.to_string().contains("fatal 2"));
}

#[test]
fn build_xyz_hedge_fill_record_handles_buy_sell_fill_avg_and_zero_delta() {
    let cfg = example_cfg();
    let hl_fee_rate = cfg.hl_fee_rate(false);
    assert!(
        build_xyz_hedge_fill_record(
            "0x01".into(),
            Decimal::ZERO,
            None,
            Decimal::new(100, 0),
            Decimal::ZERO,
            hl_fee_rate,
        )
        .is_none()
    );

    let buy = build_xyz_hedge_fill_record(
        "0x02".into(),
        Decimal::new(5, 1),
        None,
        Decimal::new(100, 0),
        Decimal::new(5, 1),
        hl_fee_rate,
    )
    .unwrap();
    assert_eq!(buy.venue, "hyperliquid_xyz");
    assert_eq!(buy.side, "buy");
    assert_eq!(buy.price_source, "limit");
    assert_eq!(buy.fee_source, "configured_rate");
    assert!((buy.size - 0.5).abs() < 1e-12);
    assert!((buy.fee - 0.5 * 100.0 * hl_fee_rate).abs() < 1e-12);

    let sell = build_xyz_hedge_fill_record(
        "0x03".into(),
        Decimal::new(-25, 2),
        Some(Decimal::new(795, 1)),
        Decimal::new(80, 0),
        Decimal::new(25, 2),
        hl_fee_rate,
    )
    .unwrap();
    assert_eq!(sell.side, "sell");
    assert_eq!(sell.price_source, "fill");
    assert!((sell.price - 79.5).abs() < 1e-12);
    assert!((sell.size - 0.25).abs() < 1e-12);
    assert!((sell.position_after - 0.25).abs() < 1e-12);
}

#[test]
fn is_fatal_verify_error_covers_resting_and_identity_limit_keywords() {
    assert!(is_fatal_verify_error(
        &HlSubmitOutcome::UnexpectedResting { order_id: 1 },
        "anything"
    ));
    for msg in [
        "Arcus fill client ID differs from the journaled intent",
        "Arcus fill t1 exceeded the journaled IOC limit",
        "Arcus fills sum conflicts / conflicting order",
        "Arcus fill t1 has non-positive size/price",
        "Arcus fill for order o1 has empty trade_id",
        "Arcus open orders response contains a foreign market",
    ] {
        assert!(
            is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, msg),
            "expected fatal keyword match for: {msg}"
        );
    }
    assert!(!is_fatal_verify_error(
        &HlSubmitOutcome::CanceledAck,
        "temporary HTTP 503 service unavailable"
    ));
}

#[test]
fn should_refresh_account_enforces_interval_and_monotonic_bounds() {
    let clk = VirtualClock::new(1_700_000_000_000);
    let t0 = clk.now_monotonic_ns().0;
    assert!(should_refresh_account(None, t0, 1_000));
    assert!(!should_refresh_account(Some(t0), t0, 1_000));
    assert!(!should_refresh_account(Some(t0), t0 + 999_000_000, 1_000));
    assert!(should_refresh_account(Some(t0), t0 + 1_000_000_000, 1_000));
    assert!(should_refresh_account(Some(t0), t0 + 2_500_000_000, 1_000));
    assert!(!should_refresh_account(Some(t0 + 50_000_000), t0, 1_000));
    assert!(should_refresh_account(Some(t0), t0, 0));
}

#[test]
fn classify_poll_error_maps_known_static_reasons_and_redacts_unknown() {
    for reason in KNOWN_POLL_REASONS {
        let direct = anyhow::anyhow!("{reason}");
        assert_eq!(classify_poll_error(&direct), *reason);
        let wrapped = anyhow::anyhow!("{reason}").context("outer poll failure");
        assert_eq!(classify_poll_error(&wrapped), *reason);
    }
    let sensitive = anyhow::anyhow!(
        "HTTP 429 from https://example.invalid/info?user=0x1111 header x-secret=abc"
    );
    assert_eq!(classify_poll_error(&sensitive), "poll_failed");
}

#[test]
fn cached_account_freshness_respects_spread_and_post_reconcile_book_age() {
    let cfg = example_cfg();
    let now = 100_000_u64;
    let clk = VirtualClock::new(now);
    let mut v = Valuation {
        sampled_mono_ns: clk.now_monotonic_ns().0,
        sampled_ms: now,
        arc: ArcusBookSnapshot {
            source_ms: now,
            receipt_ms: now,
            bid_px: 100.into(),
            ask_px: 101.into(),
            bid_sz: Decimal::ONE,
            ask_sz: Decimal::ONE,
        },
        hl: hyperliquid::ValidatedBook::from_bbo(hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: now,
            bid: 100.into(),
            ask: 101.into(),
            bid_size: Decimal::ONE,
            ask_size: Decimal::ONE,
        }),
        hl_rx: now,
        account: VenueSnapshot {
            core_time: now - cfg.account_refresh_interval_ms,
            inv_arc: Decimal::ZERO,
            inv_xyz: Decimal::ZERO,
            hl_equity: 100.into(),
            arc_equity: 100.into(),
            arc_margin_used: Decimal::ZERO,
            hl_margin_used: Decimal::ZERO,
            hl_liq_px: None,
            hl_oracle_px: None,
            hl_oracle_request_ms: None,
            hl_market: None,
            hl_account_time_ms: now - cfg.account_refresh_interval_ms,
        },
    };
    assert!(v.fresh(&cfg, now).is_ok());

    v.arc.source_ms = now + 1_500;
    let skew_err = v.fresh(&cfg, now).unwrap_err();
    assert_eq!(
        classify_poll_error(&skew_err),
        "legs and account valuation times are too far apart"
    );

    v.arc.source_ms = now;
    v.account.core_time = now + 251;
    v.account.hl_account_time_ms = now + 251;
    let aged_err = v.fresh(&cfg, now + 251).unwrap_err();
    assert_eq!(classify_poll_error(&aged_err), "stale_arcus_book");
}

#[test]
fn run_check_passes_with_usdg_arcus_and_usdc_hyperliquid_policy() {
    let clk = VirtualClock::new(1_796_169_500_000);
    run_check(Path::new("config.arcus_xyz_basis.example.toml"), &clk).unwrap();
}

#[test]
fn scoped_open_orders_ignores_foreign_markets_and_fails_closed_on_target_market() {
    let arc_foreign: crate::exchanges::arcus::Order = serde_json::from_value(json!({
        "orderId": "arc-foreign",
        "clientId": null,
        "marketId": 99,
        "side": "BUY",
        "status": "OPEN",
        "price": "100.0",
        "originalSize": "0.1",
        "remainingSize": "0.1",
        "createdAt": 1,
        "updatedAt": 2
    }))
    .unwrap();
    let arc_target: crate::exchanges::arcus::Order = serde_json::from_value(json!({
        "orderId": "arc-target",
        "clientId": null,
        "marketId": 15,
        "side": "SELL",
        "status": "OPEN",
        "price": "100.0",
        "originalSize": "0.1",
        "remainingSize": "0.1",
        "createdAt": 1,
        "updatedAt": 2
    }))
    .unwrap();
    let hl_foreign = hyperliquid::OpenOrder {
        coin: "xyz:META".into(),
        side: "A".into(),
        limit_px: "100.0".into(),
        sz: "0.1".into(),
        oid: 11,
        timestamp: 1_796_000_000_000,
        cloid: None,
        original_size: None,
    };
    let hl_target = hyperliquid::OpenOrder {
        coin: "xyz:NVDA".into(),
        side: "B".into(),
        limit_px: "100.0".into(),
        sz: "0.1".into(),
        oid: 12,
        timestamp: 1_796_000_000_000,
        cloid: None,
        original_size: None,
    };

    assert_eq!(
        count_scoped_open_orders(
            &[arc_foreign],
            15,
            std::slice::from_ref(&hl_foreign),
            "xyz:NVDA"
        ),
        (0, 0, 1, 1)
    );
    assert_eq!(
        count_scoped_open_orders(&[arc_target], 15, &[hl_foreign, hl_target], "xyz:NVDA"),
        (1, 1, 0, 1)
    );
}

#[test]
fn cross_venue_tail_risk_enforces_arcus_margin_imbalance_and_missing_peg_fail_closed() {
    use crate::strategy::tail_risk::{TailRiskAction, TailRiskConfig};

    let cfg = TailRiskConfig::default();
    let ts_ms = 1_796_169_500_000;
    let base_account = VenueSnapshot {
        core_time: ts_ms,
        inv_arc: Decimal::ZERO,
        inv_xyz: Decimal::ZERO,
        hl_equity: 100.into(),
        arc_equity: 100.into(),
        arc_margin_used: Decimal::ZERO,
        hl_margin_used: Decimal::ZERO,
        hl_liq_px: None,
        hl_oracle_px: None,
        hl_oracle_request_ms: None,
        hl_market: None,
        hl_account_time_ms: ts_ms,
    };

    let missing_peg = evaluate_arcus_xyz_live_tail_risk(
        ts_ms,
        &base_account,
        100.into(),
        &cfg,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(missing_peg.action, TailRiskAction::ReduceOnly);
    assert!(
        missing_peg
            .reasons
            .iter()
            .any(|r| r == "missing_peg_coverage:USDG")
    );
    assert!(
        missing_peg
            .reasons
            .iter()
            .any(|r| r == "missing_peg_coverage:USDC")
    );

    let imbalanced_account = VenueSnapshot {
        hl_equity: 400.into(),
        arc_equity: 100.into(),
        ..base_account.clone()
    };
    let imbalanced = evaluate_arcus_xyz_live_tail_risk(
        ts_ms,
        &imbalanced_account,
        100.into(),
        &cfg,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(imbalanced.action, TailRiskAction::ReduceOnly);
    assert!(
        imbalanced
            .reasons
            .iter()
            .any(|r| r == "cross_venue_equity_imbalance")
    );

    let arc_margin_breach_account = VenueSnapshot {
        arc_margin_used: 90.into(),
        ..base_account
    };
    let breached = evaluate_arcus_xyz_live_tail_risk(
        ts_ms,
        &arc_margin_breach_account,
        100.into(),
        &cfg,
        &Default::default(),
    )
    .unwrap();
    assert_eq!(breached.action, TailRiskAction::HaltAndFlatten);
}

#[test]
fn corporate_action_monitor_config_defaults_and_examples_fail_closed() {
    assert!(
        crate::strategy::arcus_xyz_basis::CorporateActionMonitorConfig::default()
            .fail_closed_on_fetch_error
    );
    assert!(
        crate::strategy::sequential_basis::EntropyLighterConfig::default()
            .corporate_actions
            .fail_closed_on_fetch_error
    );

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let arc_xyz_cfg = load_config(&root.join("config.arcus_xyz_basis.example.toml")).unwrap();
    assert!(arc_xyz_cfg.corporate_actions.enabled);
    assert!(arc_xyz_cfg.corporate_actions.fail_closed_on_fetch_error);

    let arc_lighter_cfg = crate::runtime::runners::arcus_lighter::load_config(
        &root.join("config.arcus_lighter_basis.example.toml"),
    )
    .unwrap();
    assert!(
        arc_lighter_cfg.corporate_actions.fail_closed_on_fetch_error,
        "config.arcus_lighter_basis.example.toml must fail closed on corporate action fetch error"
    );

    for rel in [
        "config.entropy_lighter_basis.example.toml",
        "config.trade_xyz_lighter_basis.example.toml",
    ] {
        let cfg = crate::runtime::runners::entropy_lighter::load_config(&root.join(rel)).unwrap();
        assert!(
            cfg.corporate_actions.fail_closed_on_fetch_error,
            "{rel} must fail closed on corporate action fetch error"
        );
    }
}

#[test]
fn followup_submission_trace_records_observed_replies_without_fabricating_wire_time() {
    use crate::runtime::runners::arcus_xyz::live_reconcile::submission_latency;
    use aleph_domain::{LatencyStage, MonotonicNs};
    let rejected = hyperliquid::SubmissionError::Rejected("synthetic rejection".into());
    let unknown = hyperliquid::SubmissionError::Uncertain("lost response".into());
    for (response, ack) in [
        (Ok(()), 30),
        (Err(rejected.into()), 30),
        (Err(unknown.into()), 0),
        (Err(anyhow::anyhow!("local request build failed")), 0),
    ] {
        let trace =
            submission_latency(MonotonicNs(10), MonotonicNs(20), MonotonicNs(30), &response);
        assert_eq!(trace.get(LatencyStage::Signed), 20);
        assert_eq!(trace.get(LatencyStage::WireSent), 0);
        assert_eq!(trace.get(LatencyStage::VenueAck), ack);
    }
}
