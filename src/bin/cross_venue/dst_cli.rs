use aleph_exec::dst::{DstConfig, run_dst_seed_sweep_with_cross_day, run_dst_simulation};
use anyhow::{Context, Result, bail, ensure};
use std::ops::RangeInclusive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DstTarget {
    Single(u64),
    Sweep(RangeInclusive<u64>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DstCliArgs {
    pub target: DstTarget,
    pub steps: usize,
    pub threads: usize,
    pub cross_day_rollover: bool,
}

fn parse_seed_range(raw: &str) -> Result<RangeInclusive<u64>> {
    let (start_raw, end_raw) = raw
        .split_once("..=")
        .context("--seeds expects inclusive range <start>..=<end>")?;
    let start = start_raw
        .parse::<u64>()
        .context("invalid --seeds start u64")?;
    let end = end_raw.parse::<u64>().context("invalid --seeds end u64")?;
    ensure!(start <= end, "--seeds range start must be <= end");
    Ok(start..=end)
}

pub(super) fn parse_args(args: &[String]) -> Result<DstCliArgs> {
    let mut seed: Option<u64> = None;
    let mut seeds: Option<RangeInclusive<u64>> = None;
    let mut steps: usize = 500;
    let mut threads: usize = 1;
    let mut cross_day_rollover = false;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if let Some(raw) = arg.strip_prefix("--seed=") {
            ensure!(seed.is_none(), "duplicate --seed flag");
            seed = Some(raw.parse::<u64>().context("invalid --seed u64 value")?);
            idx += 1;
        } else if arg == "--seed" {
            ensure!(seed.is_none(), "duplicate --seed flag");
            let raw = args
                .get(idx + 1)
                .context("--seed requires a u64 argument")?;
            seed = Some(raw.parse::<u64>().context("invalid --seed u64 value")?);
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--seeds=") {
            ensure!(seeds.is_none(), "duplicate --seeds flag");
            seeds = Some(parse_seed_range(raw)?);
            idx += 1;
        } else if arg == "--seeds" {
            ensure!(seeds.is_none(), "duplicate --seeds flag");
            let raw = args
                .get(idx + 1)
                .context("--seeds requires a <start>..=<end> argument")?;
            seeds = Some(parse_seed_range(raw)?);
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--steps=") {
            steps = raw
                .parse::<usize>()
                .context("invalid --steps usize value")?;
            idx += 1;
        } else if arg == "--steps" {
            let raw = args
                .get(idx + 1)
                .context("--steps requires a usize argument")?;
            steps = raw
                .parse::<usize>()
                .context("invalid --steps usize value")?;
            idx += 2;
        } else if let Some(raw) = arg.strip_prefix("--threads=") {
            threads = raw
                .parse::<usize>()
                .context("invalid --threads usize value")?;
            idx += 1;
        } else if arg == "--threads" {
            let raw = args
                .get(idx + 1)
                .context("--threads requires a usize argument")?;
            threads = raw
                .parse::<usize>()
                .context("invalid --threads usize value")?;
            idx += 2;
        } else if arg == "--cross-day-rollover" {
            cross_day_rollover = true;
            idx += 1;
        } else {
            bail!(
                "unknown dst-sim argument '{arg}'; usage: cross_venue dst-sim (--seed <u64> | --seeds <start>..=<end>) [--steps <N>] [--threads <N>] [--cross-day-rollover]"
            );
        }
    }

    ensure!(steps >= 1, "--steps must be >= 1");
    ensure!(threads >= 1, "--threads must be >= 1");
    let target = match (seed, seeds) {
        (Some(s), None) => DstTarget::Single(s),
        (None, Some(range)) => DstTarget::Sweep(range),
        (Some(_), Some(_)) => bail!("--seed and --seeds are mutually exclusive"),
        (None, None) => bail!(
            "missing required --seed <u64> or --seeds <start>..=<end>; usage: cross_venue dst-sim (--seed <u64> | --seeds <start>..=<end>) [--steps <N>] [--threads <N>] [--cross-day-rollover]"
        ),
    };
    Ok(DstCliArgs {
        target,
        steps,
        threads,
        cross_day_rollover,
    })
}

pub(super) fn run(args: &[String]) -> Result<()> {
    let parsed = parse_args(args)?;
    match parsed.target {
        DstTarget::Single(seed) => {
            let cfg = DstConfig {
                cross_day_rollover: parsed.cross_day_rollover,
                ..DstConfig::for_seed(seed, parsed.steps)
            };
            let report = run_dst_simulation(&cfg)?;
            super::print(&report)?;
            ensure!(report.passed, "DST simulation failed invariants");
        }
        DstTarget::Sweep(range) => {
            let report = run_dst_seed_sweep_with_cross_day(
                range,
                parsed.steps,
                parsed.threads,
                parsed.cross_day_rollover,
            )?;
            super::print(&report)?;
            ensure!(report.passed, "DST sweep simulation failed invariants");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_space_and_equals_forms() {
        let a =
            parse_args(&["--seed".into(), "42".into(), "--steps".into(), "250".into()]).unwrap();
        assert_eq!(
            a,
            DstCliArgs {
                target: DstTarget::Single(42),
                steps: 250,
                threads: 1,
                cross_day_rollover: false,
            }
        );

        let b = parse_args(&["--seed=99".into()]).unwrap();
        assert_eq!(
            b,
            DstCliArgs {
                target: DstTarget::Single(99),
                steps: 500,
                threads: 1,
                cross_day_rollover: false,
            }
        );

        let s = parse_args(&[
            "--seeds=1..=4".into(),
            "--threads".into(),
            "2".into(),
            "--steps=50".into(),
            "--cross-day-rollover".into(),
        ])
        .unwrap();
        assert_eq!(
            s,
            DstCliArgs {
                target: DstTarget::Sweep(1..=4),
                steps: 50,
                threads: 2,
                cross_day_rollover: true,
            }
        );

        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&["--seed=1".into(), "--seeds=1..=2".into()]).is_err());
        assert!(parse_args(&["--seeds=5..=1".into()]).is_err());
        assert!(parse_args(&["--seed".into(), "42".into(), "--threads=0".into()]).is_err());
        assert!(parse_args(&["--seed".into(), "42".into(), "--steps".into(), "0".into()]).is_err());
        assert!(parse_args(&["--seed".into(), "42".into(), "--unknown".into()]).is_err());
    }
}
