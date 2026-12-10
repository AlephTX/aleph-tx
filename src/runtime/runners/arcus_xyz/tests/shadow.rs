use super::example_cfg;
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::hyperliquid;
use crate::runtime::runners::arcus_xyz::corporate_actions::{
    CorporateActionTracker, corporate_action_http_client,
};
use crate::runtime::runners::arcus_xyz::risk::{
    HardCapPolicy, PersistentHaltGate, enforce_rts6_startup_gates,
};
use crate::runtime::runners::arcus_xyz::shadow_state::{
    ShadowLivePollOutcome, ShadowRunnerState, reconcile_shadow_positions_from_readings,
    resolve_shadow_readonly_accounts,
};
use crate::runtime::runners::arcus_xyz::{
    append_path_suffix, effective_halt_state_path, shadow_daily_loss_state_path,
};
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusXyzBasisEngine, BasisAction, BasisExecutionMode, VenueOrderConstraints,
    lock_state_file,
};
use crate::strategy::oneleg::{
    BasisVenue, OneLegRecoveryDecision, OneLegRecoveryInput, OrphanImplementationShortfall,
    OrphanOutcome, OrphanShortfallInput, evaluate_oneleg_recovery,
};
use rust_decimal::Decimal;
use serde_json::json;
use std::fs;

async fn spawn_mock_venue(
    status_codes: Vec<(u16, &'static str)>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/order");
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (code, body) in status_codes {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                requests.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let status_text = match code {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Bad Request",
                };
                let resp = format!(
                    "HTTP/1.1 {code} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
        requests
    });
    (url, handle)
}

#[test]
fn wp3_shadow_runner_persists_daily_loss_enforces_lease_simulates_fills_and_reconciles() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("shadow-daily-loss.json");
    cfg.persist_ms = 0;
    cfg.entry_bp = 8.0;
    cfg.exit_bp = 0.0;
    cfg.require_arcus_cancel_lease = true;
    cfg.account_refresh_interval_ms = 500;
    let mut shadow =
        ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
            .unwrap();

    let arc = ArcusBookSnapshot {
        source_ms: 10_000,
        receipt_ms: 10_000,
        bid_px: Decimal::new(9995, 2),
        bid_sz: Decimal::from(5),
        ask_px: Decimal::new(9996, 2),
        ask_sz: Decimal::from(5),
    };
    let hl = hyperliquid::ValidatedBook {
        bbo: hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: 10_000,
            bid: Decimal::new(10012, 2),
            bid_size: Decimal::from(5),
            ask: Decimal::new(10014, 2),
            ask_size: Decimal::from(5),
        },
        bids: vec![(Decimal::new(10012, 2), Decimal::from(5))],
        asks: vec![(Decimal::new(10014, 2), Decimal::from(5))],
    };
    let blocked = shadow
        .step(10_000, 10_000, 10_000, &arc, &hl, false)
        .unwrap();
    assert!(matches!(
        blocked,
        BasisAction::Hold {
            reason: "arcus_cancel_lease_required"
        }
    ));

    let entered = shadow
        .step(10_100, 10_100, 10_100, &arc, &hl, true)
        .unwrap();
    assert!(
        matches!(entered, BasisAction::EnterPairIoc { .. }),
        "{entered:?}"
    );
    assert_eq!(shadow.simulated_fills, 1);
    assert!(shadow.sim_inv_arc > Decimal::ZERO);
    assert!(!cfg.daily_loss_state_path.exists());
    let shadow_dl = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
    assert!(shadow_dl.exists());
    assert!(append_path_suffix(&shadow_dl, ".lock").exists());

    let drift = shadow.reconcile_live_positions_readonly(10_700, Decimal::ZERO, Decimal::ZERO);
    assert!(drift.is_some());
    assert_eq!(shadow.reconcile_drifts, 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn wp3_mock_exchange_stress_single_leg_failure_and_halt_recovery() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let halt_path = root.join("halt-state.json");
    let cap_path = root.join("hard-cap.json");
    fs::write(
        &cap_path,
        r#"{"max_order_usd":500.0,"max_position_usd":2000.0,"max_total_notional_usd":2000.0,"max_daily_loss_pct":0.05,"equity_weight":1.0}"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("dl.json");
    cfg.halt_state_path = Some(halt_path.clone());
    cfg.hard_cap_file_path = Some(cap_path.clone());
    cfg.persist_ms = 0;
    cfg.scan_gates_enabled = true;
    cfg.scan_gates.known_clock_offset_upper_ms = 50;
    let _cap = HardCapPolicy::load_readonly(&cap_path).unwrap();
    let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    let mut halt_gate = PersistentHaltGate::open(cfg.halt_state_path.clone()).unwrap();

    let (arc_url, arc_req_task) = spawn_mock_venue(vec![
        (200, r#"{"filled":true,"avg_px":"100.00"}"#),
        (200, r#"{"flattened":true,"avg_px":"99.90"}"#),
    ])
    .await;
    let (hl_url, hl_req_task) = spawn_mock_venue(vec![
        (400, r#"{"error":"ioc_no_fill"}"#),
        (429, r#"{"error":"429 too many requests"}"#),
    ])
    .await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let (r1, r2) = tokio::join!(
        client
            .post(&arc_url)
            .json(&json!({"leg":"arc","side":"buy","qty":"1.0"}))
            .send(),
        client
            .post(&hl_url)
            .json(&json!({"leg":"hl","side":"sell","qty":"1.0"}))
            .send(),
    );
    assert_eq!(r1.unwrap().status().as_u16(), 200);
    assert_eq!(r2.unwrap().status().as_u16(), 400);

    let rec = evaluate_oneleg_recovery(
        &cfg.oneleg_recovery,
        &OneLegRecoveryInput {
            first_leg_venue: BasisVenue::Arcus,
            first_leg_is_buy: true,
            first_leg_fill_px: Decimal::from(100),
            first_leg_current_bid: Decimal::new(9990, 2),
            first_leg_current_ask: Decimal::new(9992, 2),
            hedge_venue_touch_px: Decimal::new(10008, 2),
            roundtrip_fee_bps: cfg.total_roundtrip_fee_bps(),
            elapsed_ms: 150,
        },
    );
    let flatten_px = match rec {
        OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
            flatten_limit_px, ..
        } => flatten_limit_px,
        other => panic!("expected AbortAndFlattenFirstLeg, got {other:?}"),
    };
    let flat_resp = client
        .post(&arc_url)
        .json(&json!({"leg":"arc","side":"sell","reduce_only":true,"limit_px":flatten_px.to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(flat_resp.status().as_u16(), 200);
    let shortfall = OrphanImplementationShortfall::compute(OrphanShortfallInput {
        intent_id: "mock-orphan-1",
        first_leg_venue: BasisVenue::Arcus,
        recovery_venue: BasisVenue::Arcus,
        first_leg_is_buy: true,
        qty: Decimal::ONE,
        decision_first_px: Decimal::from(100),
        actual_first_fill_px: Decimal::from(100),
        decision_hedge_px: Decimal::new(10008, 2),
        actual_recovery_px: Decimal::new(9990, 2),
        expected_paired_edge_bps: cfg.entry_bp,
        fees_paid_bps: cfg.arcus_entry_fee_bps + cfg.arcus_exit_fee_bps,
        outcome: OrphanOutcome::AbortedAndFlattened,
    });
    assert!(shortfall.total_shortfall_bps > 10.0);

    engine.record_hedge_miss(100_000);
    engine.record_hedge_miss(120_000);
    let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
    let arc_snap = ArcusBookSnapshot {
        source_ms: 120_050,
        receipt_ms: 120_050,
        bid_px: Decimal::new(9990, 2),
        bid_sz: Decimal::from(5),
        ask_px: Decimal::new(9991, 2),
        ask_sz: Decimal::from(5),
    };
    let hl_snap = hyperliquid::ValidatedBook {
        bbo: hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: 120_050,
            bid: Decimal::new(10020, 2),
            bid_size: Decimal::from(5),
            ask: Decimal::new(10022, 2),
            ask_size: Decimal::from(5),
        },
        bids: vec![(Decimal::new(10020, 2), Decimal::from(5))],
        asks: vec![(Decimal::new(10022, 2), Decimal::from(5))],
    };
    let paused = engine.on_books(120_060, &arc_snap, &hl_snap, 120_050, &guard, true);
    assert!(matches!(
        paused,
        BasisAction::Hold {
            reason: "scan_gate_asymmetric_open_pause"
        }
    ));

    let r_429 = client
        .post(&hl_url)
        .json(&json!({"probe":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_429.status().as_u16(), 429);
    halt_gate
        .record_halt(
            200_000,
            PersistentHaltGate::classify_error("429 Too Many Requests"),
        )
        .unwrap();
    assert!(halt_gate.can_resume(201_000).is_err());
    assert!(halt_gate.can_resume(206_000).is_ok());

    halt_gate
        .record_halt(
            210_000,
            PersistentHaltGate::classify_error("daily_loss_limit_breached"),
        )
        .unwrap();
    let mut restarted_gate = PersistentHaltGate::open(Some(halt_path)).unwrap();
    assert!(restarted_gate.can_resume(999_999_999).is_err());
    restarted_gate
        .manual_unlock(1_000_000_000, "test unlock")
        .unwrap();
    assert!(restarted_gate.can_resume(999_999_999).is_ok());

    assert_eq!(arc_req_task.await.unwrap().len(), 2);
    assert_eq!(hl_req_task.await.unwrap().len(), 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wp3_gap1_shadow_readonly_reconciliation_handles_unconfigured_offline_and_drift() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("shadow-gap1-dl.json");
    cfg.account_refresh_interval_ms = 500;

    let ro_env = root.join("readonly.env");
    fs::write(
        &ro_env,
        "ARCUS_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111\nARCUS_ACCOUNT_INDEX=2\nHYPERLIQUID_ACCOUNT_ADDRESS=0x2222222222222222222222222222222222222222\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ro_env, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let parsed = resolve_shadow_readonly_accounts(Some(&ro_env))
        .unwrap()
        .expect("should resolve readonly accounts without private keys");
    assert_eq!(
        parsed.hl_account,
        "0x2222222222222222222222222222222222222222"
    );

    let mut shadow =
        ShadowRunnerState::open_with_constraints(cfg, VenueOrderConstraints::default()).unwrap();
    shadow.sim_inv_arc = Decimal::ONE;
    shadow.sim_inv_xyz = -Decimal::ONE;

    assert!(matches!(
        reconcile_shadow_positions_from_readings(&mut shadow, 1_000, None),
        ShadowLivePollOutcome::Unconfigured
    ));
    assert!(matches!(
        reconcile_shadow_positions_from_readings(
            &mut shadow,
            1_600,
            Some(Err("network_timeout".to_string()))
        ),
        ShadowLivePollOutcome::Offline { .. }
    ));
    assert!(matches!(
        reconcile_shadow_positions_from_readings(
            &mut shadow,
            2_200,
            Some(Ok((Decimal::ONE, -Decimal::ONE)))
        ),
        ShadowLivePollOutcome::ReconciledOk { .. }
    ));
    assert!(matches!(
        reconcile_shadow_positions_from_readings(
            &mut shadow,
            2_800,
            Some(Ok((Decimal::ZERO, Decimal::ZERO)))
        ),
        ShadowLivePollOutcome::DriftDetected(_)
    ));
    assert_eq!(shadow.reconcile_drifts, 1);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn shadow_daily_loss_isolation_and_default_halt_path_persist_across_restarts() {
    let root = std::env::temp_dir().join(format!(
        "arcus_xyz_shadow_halt_isolation_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("live-daily-loss.json");
    cfg.journal_path = root.join("live-journal.jsonl");
    cfg.halt_state_path = None;
    cfg.allocated_capital_usd = 1_000.0;

    let shadow =
        ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
            .unwrap();
    assert!(!cfg.daily_loss_state_path.exists());
    let live_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    assert!(!live_lock_path.exists());
    let shadow_dl = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
    assert!(shadow_dl.exists());
    assert!(append_path_suffix(&shadow_dl, ".lock").exists());
    assert!(
        ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
            .is_err()
    );
    let live_lock = lock_state_file(&live_lock_path).unwrap();
    drop(shadow);
    drop(live_lock);

    let derived_halt = effective_halt_state_path(&cfg);
    assert_eq!(derived_halt, root.join("live-daily-loss.json.halt.json"));
    let mut dl =
        DailyLossGuard::open(Some(cfg.daily_loss_state_path.clone()), 0.05, 1_000.0, 1).unwrap();
    let mut gate = PersistentHaltGate::open(Some(derived_halt.clone())).unwrap();
    assert!(enforce_rts6_startup_gates(&cfg, &mut dl, &mut gate, 900.0, 1, 60_000).is_err());
    assert!(derived_halt.exists());

    let mut reopened = PersistentHaltGate::open(Some(derived_halt)).unwrap();
    assert!(reopened.can_resume(999_999_999).is_err());
    reopened
        .manual_unlock(1_000_000_000, "test unlock")
        .unwrap();
    assert!(reopened.can_resume(999_999_999).is_ok());

    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn corporate_action_tracker_polls_arcus_endpoint_blocks_entries_and_triggers_flatten() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let responses: Vec<(u16, String)> = vec![
        (200, r#"{"corporateActions":[]}"#.to_string()),
        (
            200,
            r#"{"corporateActions":[{"symbol":"ANT-USD","kind":"split","announcedAtMs":1796169600000,"exDate":"2026-12-03","status":"UPCOMING"}]}"#.to_string(),
        ),
        (500, r#"{"error":"upstream_down"}"#.to_string()),
    ];
    let server = tokio::spawn(async move {
        let mut paths = Vec::new();
        for (code, body) in responses {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let first_line = req.lines().next().unwrap_or_default().to_string();
                paths.push(first_line);
                let status_text = if code == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {code} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        }
        paths
    });

    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir_all(&root).unwrap();
    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("corp-action-shadow-dl.json");
    cfg.persist_ms = 0;
    cfg.entry_bp = 8.0;
    cfg.exit_bp = 0.0;
    cfg.require_arcus_cancel_lease = false;
    cfg.arcus_entry_fee_bps = 0.0;
    cfg.arcus_exit_fee_bps = 0.0;
    cfg.hl_entry_fee_bps = 0.0;
    cfg.hl_exit_fee_bps = 0.0;
    cfg.corporate_actions.poll_interval_ms = 1_000;

    let mut shadow =
        ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
            .unwrap();
    let mut tracker =
        CorporateActionTracker::new(corporate_action_http_client().unwrap(), base_url, &cfg);

    let t_before_announce = 1_796_169_500_000_i64;
    let initial = tracker
        .poll_once(&cfg, &mut shadow.engine, t_before_announce)
        .await
        .unwrap();
    assert!(initial.is_none());

    let mk_arc = |ts: u64, bid: &str, ask: &str| ArcusBookSnapshot {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: bid.parse().unwrap(),
        bid_sz: Decimal::from(5),
        ask_px: ask.parse().unwrap(),
        ask_sz: Decimal::from(5),
    };
    let mk_hl = |ts: u64, bid: &str, ask: &str| hyperliquid::ValidatedBook {
        bbo: hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: ts,
            bid: bid.parse().unwrap(),
            bid_size: Decimal::from(5),
            ask: ask.parse().unwrap(),
            ask_size: Decimal::from(5),
        },
        bids: vec![(bid.parse().unwrap(), Decimal::from(5))],
        asks: vec![(ask.parse().unwrap(), Decimal::from(5))],
    };
    let t_enter = t_before_announce as u64;
    let enter = shadow
        .step(
            t_enter,
            t_enter,
            t_enter,
            &mk_arc(t_enter, "99.89", "99.90"),
            &mk_hl(t_enter, "100.10", "100.11"),
            true,
        )
        .unwrap();
    assert!(
        matches!(enter, BasisAction::EnterPairIoc { .. }),
        "{enter:?}"
    );
    assert!(shadow.sim_inv_arc > Decimal::ZERO);

    let t_after_announce = 1_796_169_605_000_i64;
    let active = tracker
        .refresh_if_due(&cfg, &mut shadow.engine, t_after_announce)
        .await
        .unwrap()
        .expect("active corporate action guard");
    assert_eq!(active.symbol, "ANT-USD");
    assert_eq!(active.action_kind, "split");
    let cutoff_ms = active.force_flat_at_ms as u64;

    let mut flat_cfg = cfg.clone();
    flat_cfg.daily_loss_state_path = root.join("corp-action-flat-shadow-dl.json");
    let mut flat_shadow =
        ShadowRunnerState::open_with_constraints(flat_cfg, VenueOrderConstraints::default())
            .unwrap();
    flat_shadow
        .engine
        .set_corporate_action(Some(active.clone()));
    let blocked_entry = flat_shadow
        .step(
            t_after_announce as u64,
            t_after_announce as u64,
            t_after_announce as u64,
            &mk_arc(t_after_announce as u64, "99.89", "99.90"),
            &mk_hl(t_after_announce as u64, "100.10", "100.11"),
            true,
        )
        .unwrap();
    assert_eq!(
        blocked_entry,
        BasisAction::Hold {
            reason: "corporate_action_open_halted"
        }
    );

    let flatten = shadow
        .step(
            cutoff_ms,
            cutoff_ms,
            cutoff_ms,
            &mk_arc(cutoff_ms, "99.99", "100.00"),
            &mk_hl(cutoff_ms, "99.99", "100.00"),
            true,
        )
        .unwrap();
    assert!(
        matches!(
            flatten,
            BasisAction::HaltAndFlatten { ref reason, .. } if reason == "corporate_action_force_flat"
        ),
        "{flatten:?}"
    );
    assert_eq!(shadow.sim_inv_arc, Decimal::ZERO);
    assert_eq!(shadow.sim_inv_xyz, Decimal::ZERO);

    let err = tracker
        .refresh_if_due(&cfg, &mut shadow.engine, t_after_announce + 5_000)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("500"));
    assert_eq!(shadow.engine.corporate_action(), Some(&active));

    let paths = server.await.unwrap();
    assert_eq!(paths.len(), 3);
    assert!(
        paths
            .iter()
            .all(|p| p.starts_with("GET /v1/corporateActions "))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wave2_sequential_bounded_shadow_flow_and_is_telemetry() {
    let root = std::env::temp_dir().join(format!(
        "arcus_xyz_wave2_seq_shadow_{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();

    let mut cfg = example_cfg();
    cfg.daily_loss_state_path = root.join("seq-dl.json");
    cfg.persist_ms = 0;
    cfg.require_arcus_cancel_lease = false;
    cfg.execution_mode = BasisExecutionMode::SequentialBounded;

    let mut shadow =
        ShadowRunnerState::open_with_constraints(cfg, VenueOrderConstraints::default()).unwrap();

    let arc = ArcusBookSnapshot {
        source_ms: 100_000,
        receipt_ms: 100_000,
        bid_px: Decimal::new(9998, 2),
        bid_sz: Decimal::from(5),
        ask_px: Decimal::new(10000, 2),
        ask_sz: Decimal::from(5),
    };
    let hl = hyperliquid::ValidatedBook {
        bbo: hyperliquid::BestBidAsk {
            coin: "xyz:ANT".into(),
            timestamp_ms: 100_000,
            bid: Decimal::new(10025, 2),
            bid_size: Decimal::from(5),
            ask: Decimal::new(10027, 2),
            ask_size: Decimal::from(5),
        },
        bids: vec![(Decimal::new(10025, 2), Decimal::from(5))],
        asks: vec![(Decimal::new(10027, 2), Decimal::from(5))],
    };

    let act = shadow
        .step(100_000, 100_000, 100_000, &arc, &hl, true)
        .unwrap();
    assert!(matches!(act, BasisAction::EnterPairIoc { .. }));
    assert_eq!(shadow.simulated_fills, 1);
    assert_eq!(shadow.sim_inv_arc, -shadow.sim_inv_xyz);
    let is_rec = shadow.last_is_record.as_ref().expect("IS record emitted");
    assert_eq!(is_rec.execution_mode, BasisExecutionMode::SequentialBounded);
    assert_eq!(is_rec.leg1_venue, BasisVenue::Arcus);
    assert_eq!(is_rec.leg2_venue, BasisVenue::Hyperliquid);
    assert_eq!(is_rec.leg1_filled_qty, is_rec.leg2_filled_qty);
    assert!(is_rec.explicit_fees_bps > 0.0);

    fs::remove_dir_all(root).unwrap();
}
