use super::{DstConfig, DstReport, run_dst_simulation};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;

/// Aggregated summary of running a batch DST seed range across worker threads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DstSweepReport {
    pub passed: bool,
    pub seeds_tested: usize,
    pub steps_per_seed: usize,
    pub threads: usize,
    pub total_faults_injected: u64,
    pub max_capital_conservation_err: f64,
    pub max_abs_orphan_after_drain: f64,
    pub max_reserved_gap: f64,
    pub reports: Vec<DstReport>,
}

/// Run [`run_dst_simulation`] deterministically across `seeds` using `threads` workers.
pub fn run_dst_seed_sweep(
    seeds: RangeInclusive<u64>,
    steps: usize,
    threads: usize,
) -> Result<DstSweepReport> {
    run_dst_seed_sweep_inner(seeds, steps, threads, false)
}

/// Run [`run_dst_simulation`] across `seeds` with cross-day UTC/DMS/WS-rollover chaos enabled.
pub fn run_dst_seed_sweep_with_cross_day(
    seeds: RangeInclusive<u64>,
    steps: usize,
    threads: usize,
    cross_day_rollover: bool,
) -> Result<DstSweepReport> {
    run_dst_seed_sweep_inner(seeds, steps, threads, cross_day_rollover)
}

fn run_dst_seed_sweep_inner(
    seeds: RangeInclusive<u64>,
    steps: usize,
    threads: usize,
    cross_day_rollover: bool,
) -> Result<DstSweepReport> {
    ensure!(!seeds.is_empty(), "DST seed range must be non-empty");
    ensure!(steps >= 1, "DST steps must be >= 1");
    ensure!(threads >= 1, "DST threads must be >= 1");
    let first = *seeds.start();
    let count = usize::try_from(u128::from(*seeds.end() - first) + 1)
        .context("DST seed range exceeds addressable memory")?;
    let worker_count = threads.min(count);
    let mut reports = Vec::new();
    reports
        .try_reserve_exact(count)
        .context("DST report allocation")?;

    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        handles
            .try_reserve_exact(worker_count)
            .context("DST worker allocation")?;
        let mut offset = 0;
        for worker in 0..worker_count {
            let len = count / worker_count + usize::from(worker < count % worker_count);
            let start = first + offset as u64;
            offset += len;
            handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                (0..len)
                    .map(|i| {
                        let cfg = DstConfig {
                            cross_day_rollover,
                            ..DstConfig::for_seed(start + i as u64, steps)
                        };
                        run_dst_simulation(&cfg)
                    })
                    .collect::<Result<Vec<_>>>()
            })?);
        }
        // Joining in seed order preserves the serial report order independently of scheduling.
        for handle in handles {
            reports.extend(
                handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("DST sweep worker thread panicked"))??,
            );
        }
        Ok(())
    })?;

    let passed = reports.iter().all(|r| r.passed);
    let total_faults_injected = reports.iter().map(|r| r.faults_injected).sum();
    let max_capital_conservation_err = reports
        .iter()
        .map(|r| r.capital_conservation_err)
        .fold(0.0_f64, f64::max);
    let max_abs_orphan_after_drain = reports
        .iter()
        .map(|r| r.max_abs_orphan_after_drain)
        .fold(0.0_f64, f64::max);
    let max_reserved_gap = reports
        .iter()
        .map(|r| r.max_reserved_gap)
        .fold(0.0_f64, f64::max);

    Ok(DstSweepReport {
        passed,
        seeds_tested: reports.len(),
        steps_per_seed: steps,
        threads: worker_count,
        total_faults_injected,
        max_capital_conservation_err,
        max_abs_orphan_after_drain,
        max_reserved_gap,
        reports,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dst::DstRng;

    #[test]
    fn domain_rng_streams_are_independent_and_deterministic() {
        let a1 = DstRng::for_domain(42, "dst:market");
        let a2 = DstRng::for_domain(42, "dst:market");
        let b = DstRng::for_domain(42, "dst:ws");
        let mut s1 = a1;
        let mut s2 = a2;
        let mut sb = b;
        let seq1: Vec<u64> = (0..8).map(|_| s1.next_u64()).collect();
        let seq2: Vec<u64> = (0..8).map(|_| s2.next_u64()).collect();
        let seqb: Vec<u64> = (0..8).map(|_| sb.next_u64()).collect();
        assert_eq!(seq1, seq2);
        assert_ne!(seq1, seqb);
    }

    #[test]
    fn inclusive_sweep_handles_range_boundaries_and_invalid_worker_count() {
        assert!(run_dst_seed_sweep(0..=u64::MAX, 1, 1).is_err());
        assert!(run_dst_seed_sweep(10..=10, 1, 0).is_err());
        let report = run_dst_seed_sweep(u64::MAX - 4..=u64::MAX, 1, 4).unwrap();
        assert_eq!(report.threads, 4);
        assert!(
            report
                .reports
                .iter()
                .map(|r| r.seed)
                .eq(u64::MAX - 4..=u64::MAX)
        );
    }

    #[test]
    fn seed_sweep_matches_single_run_and_is_thread_count_invariant() {
        let single_thread = run_dst_seed_sweep(1..=8, 80, 1).unwrap();
        let multi_thread = run_dst_seed_sweep(1..=8, 80, 4).unwrap();
        assert!(single_thread.passed);
        assert_eq!(single_thread.seeds_tested, 8);
        assert_eq!(single_thread.threads, 1);
        assert_eq!(multi_thread.threads, 4);
        assert_eq!(single_thread.reports, multi_thread.reports);
        assert_eq!(
            single_thread.total_faults_injected,
            multi_thread.total_faults_injected
        );
        for rep in &single_thread.reports {
            let direct = run_dst_simulation(&DstConfig::for_seed(rep.seed, 80)).unwrap();
            assert_eq!(rep.state_hash, direct.state_hash);
            assert_eq!(rep, &direct);
        }
    }
}
