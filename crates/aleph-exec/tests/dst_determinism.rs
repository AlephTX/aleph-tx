//! CI determinism and sensitivity gates for the `aleph-exec` deterministic simulator (`W11-1`).

use aleph_exec::dst::{DstConfig, DstReport, run_dst_seed_sweep, run_dst_simulation};
use std::collections::BTreeSet;

fn assert_report_ok(report: &DstReport) {
    assert!(report.passed, "seed {} failed DST invariants", report.seed);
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
    assert_eq!(report.state_hash.len(), 16);
}

#[test]
fn fixed_seed_dst_state_hash_is_byte_exact() {
    let cfg = DstConfig::for_seed(42, 120);
    let r1 = run_dst_simulation(&cfg).expect("DST run 1");
    let r2 = run_dst_simulation(&cfg).expect("DST run 2");
    assert_eq!(r1, r2);
    assert_eq!(r1.state_hash, r2.state_hash);
    assert_report_ok(&r1);
}

#[test]
fn multi_seed_sweep_1_to_21_is_deterministic_and_thread_invariant() {
    let sweep = run_dst_seed_sweep(1..=21, 50, 4).expect("sweep 1..=21");
    assert!(sweep.passed);
    assert_eq!(sweep.reports.len(), 21);

    let hashes: BTreeSet<&str> = sweep
        .reports
        .iter()
        .map(|report| {
            assert_report_ok(report);
            report.state_hash.as_str()
        })
        .collect();
    assert_eq!(
        hashes.len(),
        21,
        "expected unique state_hash for every seed in 1..=21"
    );

    let single = run_dst_simulation(&DstConfig::for_seed(21, 50)).expect("single seed 21");
    assert_eq!(sweep.reports[20], single);

    let serial = run_dst_seed_sweep(1..=21, 50, 1).expect("single-thread sweep 1..=21");
    assert_eq!(serial.total_faults_injected, sweep.total_faults_injected);
    assert_eq!(serial.reports, sweep.reports);
}

#[test]
fn state_hash_sensitivity_detects_seed_and_fault_scale_changes() {
    let base = run_dst_simulation(&DstConfig::for_seed(42, 100)).expect("base seed 42");
    let other_seed = run_dst_simulation(&DstConfig::for_seed(43, 100)).expect("other seed 43");
    assert_ne!(
        base.state_hash, other_seed.state_hash,
        "state_hash must change when seed changes"
    );

    let higher_faults = run_dst_simulation(&DstConfig {
        fault_scale_bps: 15_000,
        ..DstConfig::for_seed(42, 100)
    })
    .expect("scaled faults seed 42");
    assert_ne!(
        base.state_hash, higher_faults.state_hash,
        "state_hash must change when fault_scale_bps changes"
    );
}
