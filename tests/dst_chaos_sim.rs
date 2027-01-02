//! Deterministic Single-Seed Chaos Simulation (DST) integration test suite.

use aleph_exec::dst::{DstConfig, DstReport, run_dst_simulation};
use std::collections::BTreeSet;
#[cfg(all(feature = "legacy-routes", feature = "venue-bulk"))]
use std::process::Command;
use std::sync::RwLock;

/// Prevent subprocess `fork()` during active in-process journal `flock` sessions on Linux:
/// a child process briefly inherits `O_CLOEXEC` file descriptors between `fork()` and `execve()`,
/// which would otherwise keep an `flock` alive across immediate WAL crash-recovery re-opens.
static FORK_FLOCK_GUARD: RwLock<()> = RwLock::new(());

const SEEDS: [u64; 16] = [
    1,
    2,
    7,
    13,
    42,
    99,
    256,
    1337,
    2026,
    4096,
    9999,
    31_415,
    65_535,
    100_007,
    777_777,
    0xDEAD_BEEF,
];

fn assert_report_invariants(report: &DstReport) {
    assert!(report.passed, "DST failed for seed {}", report.seed);
    assert_eq!(report.steps_executed, report.steps);
    assert!(
        report.capital_conservation_err <= 1e-9,
        "seed {} capital err {} > 1e-9",
        report.seed,
        report.capital_conservation_err
    );
    assert!(
        report.max_abs_orphan_after_drain <= 1e-9,
        "seed {} orphan {} > 1e-9",
        report.seed,
        report.max_abs_orphan_after_drain
    );
    assert!(
        report.max_reserved_gap <= 1e-9,
        "seed {} reserved gap {} > 1e-9",
        report.seed,
        report.max_reserved_gap
    );
    assert!(report.final_equity_usd.is_finite() && report.final_equity_usd > 0.0);
    assert!(
        report.orders_submitted > 0,
        "seed {} submitted no orders",
        report.seed
    );
    assert!(
        report.reconciliations > 0,
        "seed {} had no reconciliations",
        report.seed
    );
    assert_eq!(report.state_hash.len(), 16);
    let fc = &report.fault_counts;
    assert_eq!(
        report.faults_injected,
        fc.ws_reordered
            + fc.ws_dropped
            + fc.ws_disconnects
            + fc.http_429_bursts
            + fc.http_502_rejects
            + fc.uncertain_timeouts
            + fc.partial_fills
            + fc.cancel_fill_races
            + fc.crashes_injected,
        "faults_injected must include all fault classes including uncertain_timeouts"
    );
}

#[test]
fn dst_multi_seed_matrix_is_byte_exact_and_invariant_safe() {
    let _guard = FORK_FLOCK_GUARD.read().unwrap_or_else(|e| e.into_inner());
    let mut hashes = BTreeSet::new();
    let mut total_crashes = 0_u64;
    let mut total_ws_drops = 0_u64;
    let mut total_ws_reordered = 0_u64;
    let mut total_ws_disconnects = 0_u64;
    let mut total_429 = 0_u64;
    let mut total_502 = 0_u64;
    let mut total_timeouts = 0_u64;
    let mut total_partial_fills = 0_u64;
    let mut total_cancel_races = 0_u64;

    for &seed in &SEEDS {
        let cfg = DstConfig::for_seed(seed, 100);
        let first = run_dst_simulation(&cfg).expect("first DST run");
        let second = run_dst_simulation(&cfg).expect("second DST run");
        assert_eq!(
            first, second,
            "seed {seed} was not byte-exact deterministic across repeated runs"
        );
        assert_report_invariants(&first);
        hashes.insert(first.state_hash.clone());

        total_crashes += first.crashes_recovered;
        total_ws_drops += first.fault_counts.ws_dropped;
        total_ws_reordered += first.fault_counts.ws_reordered;
        total_ws_disconnects += first.fault_counts.ws_disconnects;
        total_429 += first.fault_counts.http_429_bursts;
        total_502 += first.fault_counts.http_502_rejects;
        total_timeouts += first.fault_counts.uncertain_timeouts;
        total_partial_fills += first.fault_counts.partial_fills;
        total_cancel_races += first.fault_counts.cancel_fill_races;
    }

    assert_eq!(
        hashes.len(),
        SEEDS.len(),
        "expected unique state_hash per seed"
    );
    assert!(total_crashes >= SEEDS.len() as u64);
    assert!(total_ws_drops > 0);
    assert!(total_ws_reordered > 0);
    assert!(total_ws_disconnects >= SEEDS.len() as u64);
    assert!(total_429 >= SEEDS.len() as u64);
    assert!(total_502 >= SEEDS.len() as u64);
    assert!(total_timeouts > 0);
    assert!(total_partial_fills > 0);
    assert!(total_cancel_races > 0);
}

#[test]
fn dst_forced_crash_and_wal_recovery_advances_epoch_and_clears_orphans() {
    let _guard = FORK_FLOCK_GUARD.read().unwrap_or_else(|e| e.into_inner());
    let cfg = DstConfig {
        seed: 20_260_401,
        steps: 180,
        crash_bps: 1_200,
        ..DstConfig::for_seed(20_260_401, 180)
    };
    let report = run_dst_simulation(&cfg).expect("crash-heavy DST run");
    assert_report_invariants(&report);
    assert!(report.crashes_recovered >= 2);
    assert!(report.final_session_epoch as u64 > report.crashes_recovered);
    assert_eq!(report.max_abs_orphan_after_drain, 0.0);
}

#[test]
fn dst_forced_rate_limit_429_502_and_ws_storm_recovers_cleanly() {
    let _guard = FORK_FLOCK_GUARD.read().unwrap_or_else(|e| e.into_inner());
    let cfg = DstConfig {
        seed: 88_888,
        steps: 180,
        fault_scale_bps: 25_000,
        crash_bps: 300,
        ..DstConfig::for_seed(88_888, 180)
    };
    let r1 = run_dst_simulation(&cfg).expect("storm DST run 1");
    let r2 = run_dst_simulation(&cfg).expect("storm DST run 2");
    assert_eq!(r1, r2);
    assert_report_invariants(&r1);
    assert!(r1.fault_counts.http_429_bursts >= 5);
    assert!(r1.fault_counts.http_502_rejects >= 5);
    assert!(r1.fault_counts.uncertain_timeouts >= 1);
    assert!(r1.fault_counts.ws_dropped >= 5);
    assert!(r1.fault_counts.ws_disconnects >= 2);
    assert!(r1.fault_counts.cancel_fill_races >= 3);
    assert!(r1.latency_decision_to_ack_count > 0);
}

#[cfg(all(feature = "legacy-routes", feature = "venue-bulk"))]
#[test]
fn cross_venue_dst_sim_cli_emits_deterministic_json_report() {
    let _guard = FORK_FLOCK_GUARD.write().unwrap_or_else(|e| e.into_inner());
    let bin = env!("CARGO_BIN_EXE_cross_venue");
    let run_once = |args: &[&str]| {
        let out = Command::new(bin)
            .arg("dst-sim")
            .args(args)
            .output()
            .expect("spawn cross_venue dst-sim");
        assert!(
            out.status.success(),
            "cross_venue dst-sim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("parse dst-sim JSON")
    };

    let single = ["--seed", "42", "--steps", "120"];
    let j1 = run_once(&single);
    let j2 = run_once(&single);
    assert_eq!(j1, j2);
    assert_eq!(j1["passed"], true);
    assert_eq!(j1["seed"], 42);
    assert_eq!(j1["steps"], 120);
    assert!(j1["crashes_recovered"].as_u64().unwrap_or(0) >= 1);
    assert!(j1["state_hash"].as_str().is_some_and(|s| s.len() == 16));

    let sweep = run_once(&["--seeds", "42..=43", "--steps", "120", "--threads", "2"]);
    assert_eq!(sweep["passed"], true);
    assert_eq!(sweep["seeds_tested"], 2);
    assert_eq!(sweep["reports"][0], j1);
    assert_eq!(sweep["reports"][1]["seed"], 43);
}

#[test]
fn dst_cross_day_utc_rollover_dms_daily_loss_and_ws_rollover_chaos() {
    let _guard = FORK_FLOCK_GUARD.write().unwrap_or_else(|e| e.into_inner());
    for seed in [42_u64, 99, 2026] {
        let cfg = DstConfig {
            cross_day_rollover: true,
            ..DstConfig::for_seed(seed, 160)
        };
        let r1 = run_dst_simulation(&cfg).expect("cross-day DST run 1");
        let r2 = run_dst_simulation(&cfg).expect("cross-day DST run 2");
        assert_eq!(r1, r2, "cross-day DST must be byte-exact deterministic");
        assert_report_invariants(&r1);
        assert!(
            r1.utc_day_rollovers >= 1,
            "seed {seed} expected utc_day_rollovers >= 1"
        );
        assert!(r1.dms_blocks >= 1, "seed {seed} expected dms_blocks >= 1");
        assert!(
            r1.daily_loss_blocks >= 1,
            "seed {seed} expected daily_loss_blocks >= 1"
        );
        assert!(
            r1.ws_graceful_rollovers >= 1,
            "seed {seed} expected ws_graceful_rollovers >= 1"
        );

        let base = run_dst_simulation(&DstConfig::for_seed(seed, 160)).expect("baseline DST run");
        assert_ne!(r1.state_hash, base.state_hash);
        assert_eq!(base.utc_day_rollovers, 0);
        assert_eq!(base.dms_blocks, 0);
        assert_eq!(base.daily_loss_blocks, 0);
        assert_eq!(base.ws_graceful_rollovers, 0);
    }

    #[cfg(all(feature = "legacy-routes", feature = "venue-bulk"))]
    {
        let bin = env!("CARGO_BIN_EXE_cross_venue");
        let out = Command::new(bin)
            .args([
                "dst-sim",
                "--seed",
                "42",
                "--steps",
                "160",
                "--cross-day-rollover",
            ])
            .output()
            .expect("spawn cross_venue dst-sim --cross-day-rollover");
        assert!(
            out.status.success(),
            "cross_venue dst-sim --cross-day-rollover failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse rollover JSON");
        assert_eq!(json["passed"], true);
        assert!(json["utc_day_rollovers"].as_u64().unwrap_or(0) >= 1);
        assert!(json["dms_blocks"].as_u64().unwrap_or(0) >= 1);
        assert!(json["daily_loss_blocks"].as_u64().unwrap_or(0) >= 1);
        assert!(json["ws_graceful_rollovers"].as_u64().unwrap_or(0) >= 1);
    }
}
