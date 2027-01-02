use super::example_cfg;
use super::seq::setup_test_env;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::pegs::PegSnapshot;
use crate::runtime::runners::arcus_xyz::live_exec::{
    DispatchLoopStep, ShutdownSignalProbe, dispatch_live_action,
};
use crate::runtime::runners::arcus_xyz::live_gates::check_tail_risk_gate;
use crate::runtime::runners::arcus_xyz::live_reconcile::LiveStaticCtx;
use crate::strategy::arcus_xyz_basis::{ArcusXyzBasisConfig, BasisAction};
use aleph_domain::{Clock, SystemClock};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

#[tokio::test]
async fn entry_admitted_at_decision_is_blocked_at_dispatch_when_quorum_disappears() {
    let root = std::env::temp_dir().join(format!("xyz-peg-check-{}", uuid::Uuid::new_v4()));
    let (cfg, handles, journal, gateway, mut state, valuation) = setup_test_env(
        "http://127.0.0.1:1".into(),
        "http://127.0.0.1:1".into(),
        &root,
        100.into(),
        101.into(),
        100.into(),
        101.into(),
    );
    let clock = SystemClock;
    let now = clock.now_unix_ms();
    let mut snapshot = PegSnapshot::default();
    snapshot.seed_all_fresh_for_test(now, 1.0, 42);
    let (tx, pegs) = watch::channel(snapshot);
    let ctx = LiveStaticCtx {
        pegs,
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
    let entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: 1.into(),
        arcus_limit_px: 101.into(),
        xyz_limit_px: 100.into(),
        raw_edge_bp: 20.0,
        req_edge_bp: 5.0,
        brake_scale: 1.0,
    };
    assert!(
        !check_tail_risk_gate(&ctx, &mut state, &valuation, &entry, now, true, false)
            .await
            .unwrap()
    );
    tx.send_modify(|snapshot| {
        snapshot.record_test_unavailable(1, now);
        snapshot.record_test_unavailable(4, now);
    });
    let probe = ShutdownSignalProbe {
        latch: &ShutdownLatch::new(),
        signal_name: &Arc::new(Mutex::new("test")),
        panic_flag: &std::sync::atomic::AtomicBool::new(false),
    };
    let before = std::fs::read(&cfg.journal_path).unwrap();
    let step = dispatch_live_action(&ctx, &mut state, &valuation, entry, now, true, &probe)
        .await
        .unwrap();
    assert!(matches!(step, DispatchLoopStep::Continue));
    assert_eq!(std::fs::read(&cfg.journal_path).unwrap(), before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn legacy_profile_omitting_public_peg_option_deserializes_disabled() {
    let example = include_str!("../../../../../config.arcus_xyz_basis.example.toml");
    let legacy = example.replace("live_peg_sources_enabled = false", "");
    let cfg: ArcusXyzBasisConfig = toml::from_str(&legacy).unwrap();
    assert!(!cfg.live_peg_sources_enabled);
}

#[test]
fn enabling_real_peg_inputs_enforces_the_topology_policy_even_on_direct_canary_start() {
    let mut cfg = example_cfg();
    cfg.dry_run = false;
    cfg.live_peg_sources_enabled = true;
    cfg.tail_risk.depeg_reduce_only_bps = 31.0;
    assert!(
        cfg.validate_canary_caps()
            .unwrap_err()
            .to_string()
            .contains("depeg_reduce_only_bps")
    );
    cfg.tail_risk.depeg_reduce_only_bps = 30.0;
    cfg.tail_risk.depeg_halt_bps = 76.0;
    assert!(
        cfg.validate_canary_caps()
            .unwrap_err()
            .to_string()
            .contains("depeg_halt_bps")
    );
}
