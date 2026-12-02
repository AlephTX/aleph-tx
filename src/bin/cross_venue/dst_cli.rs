use aleph_exec::dst::{DstConfig, run_dst_simulation};
use anyhow::{Context, Result, bail, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DstCliArgs {
    pub seed: u64,
    pub steps: usize,
}

pub(super) fn parse_args(args: &[String]) -> Result<DstCliArgs> {
    let mut seed: Option<u64> = None;
    let mut steps: usize = 500;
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
        } else {
            bail!(
                "unknown dst-sim argument '{arg}'; usage: cross_venue dst-sim --seed <u64> [--steps <N>]"
            );
        }
    }

    let seed = seed.context(
        "missing required --seed <u64>; usage: cross_venue dst-sim --seed <u64> [--steps <N>]",
    )?;
    ensure!(steps >= 1, "--steps must be >= 1");
    Ok(DstCliArgs { seed, steps })
}

pub(super) fn run(args: &[String]) -> Result<()> {
    let parsed = parse_args(args)?;
    let report = run_dst_simulation(&DstConfig::for_seed(parsed.seed, parsed.steps))?;
    super::print(&report)?;
    ensure!(report.passed, "DST simulation failed invariants");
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
                seed: 42,
                steps: 250
            }
        );

        let b = parse_args(&["--seed=99".into()]).unwrap();
        assert_eq!(
            b,
            DstCliArgs {
                seed: 99,
                steps: 500
            }
        );

        assert!(parse_args(&[]).is_err());
        assert!(parse_args(&["--seed".into(), "42".into(), "--steps".into(), "0".into()]).is_err());
        assert!(parse_args(&["--seed".into(), "42".into(), "--unknown".into()]).is_err());
    }
}
