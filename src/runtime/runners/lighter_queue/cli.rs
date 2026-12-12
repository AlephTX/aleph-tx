use super::USAGE;
use super::live::{run_canary_live, run_flatten_once, run_shadow};
use super::preflight::{run_canary_preflight, run_check};
use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;

#[derive(Debug, PartialEq)]
pub enum Command {
    Check {
        config: PathBuf,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
        confirm_live_canary: bool,
        duration_secs: Option<u64>,
    },
    FlattenOnce {
        config: PathBuf,
        env_path: PathBuf,
        confirm_live_canary: bool,
    },
}

pub fn parse_command(args: &[String]) -> Result<Command> {
    let Some(first) = args.first().map(String::as_str) else {
        bail!("{USAGE}");
    };
    match first {
        "--check" => {
            if args.len() == 2 {
                Ok(Command::Check {
                    config: PathBuf::from(&args[1]),
                })
            } else if args.len() == 3 && args[1] == "--config" {
                Ok(Command::Check {
                    config: PathBuf::from(&args[2]),
                })
            } else {
                bail!("{USAGE}");
            }
        }
        "--shadow" => parse_shadow(args),
        "--canary-preflight" => parse_canary(args, CanaryMode::Preflight),
        "--canary" => parse_canary(args, CanaryMode::Live),
        "--flatten-once" => parse_canary(args, CanaryMode::FlattenOnce),
        _ => bail!("{USAGE}"),
    }
}

fn parse_shadow(args: &[String]) -> Result<Command> {
    let mut config: Option<PathBuf> = None;
    let mut duration_secs = 60_u64;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = Some(PathBuf::from(args.get(i).context("missing --config")?));
            }
            "--duration-secs" => {
                i += 1;
                duration_secs = args
                    .get(i)
                    .context("missing --duration-secs")?
                    .parse()
                    .context("invalid --duration-secs")?;
                ensure!(duration_secs > 0, "--duration-secs must be > 0");
            }
            other if !other.starts_with('-') && config.is_none() => {
                config = Some(PathBuf::from(other));
            }
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    Ok(Command::Shadow {
        config: config.context(USAGE)?,
        duration_secs,
    })
}

#[derive(Clone, Copy)]
enum CanaryMode {
    Preflight,
    Live,
    FlattenOnce,
}

fn parse_canary(args: &[String], mode: CanaryMode) -> Result<Command> {
    let mut config: Option<PathBuf> = None;
    let mut env_path: Option<PathBuf> = None;
    let mut confirm = false;
    let mut duration_secs: Option<u64> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                config = Some(PathBuf::from(args.get(i).context("missing --config")?));
            }
            "--env" => {
                i += 1;
                env_path = Some(PathBuf::from(args.get(i).context("missing --env")?));
            }
            "--confirm-live-canary" => {
                confirm = true;
            }
            "--duration-secs" => {
                i += 1;
                let secs: u64 = args
                    .get(i)
                    .context("missing --duration-secs")?
                    .parse()
                    .context("invalid --duration-secs")?;
                ensure!(secs > 0, "--duration-secs must be > 0");
                duration_secs = Some(secs);
            }
            other if !other.starts_with('-') && config.is_none() => {
                config = Some(PathBuf::from(other));
            }
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    let config = config.context(USAGE)?;
    let env_path = env_path.context("missing --env <env_file>")?;
    match mode {
        CanaryMode::Preflight => Ok(Command::CanaryPreflight { config, env_path }),
        CanaryMode::Live => Ok(Command::CanaryLive {
            config,
            env_path,
            confirm_live_canary: confirm,
            duration_secs,
        }),
        CanaryMode::FlattenOnce => Ok(Command::FlattenOnce {
            config,
            env_path,
            confirm_live_canary: confirm,
        }),
    }
}

pub async fn run_cli(args: &[String]) -> Result<()> {
    let cmd = parse_command(args)?;
    match cmd {
        Command::Check { config } => {
            let out = run_check(&config)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Command::Shadow {
            config,
            duration_secs,
        } => {
            let out = run_shadow(&config, duration_secs)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Command::CanaryPreflight { config, env_path } => {
            let out = run_canary_preflight(&config, &env_path).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Command::CanaryLive {
            config,
            env_path,
            confirm_live_canary,
            duration_secs,
        } => {
            let out =
                run_canary_live(&config, &env_path, confirm_live_canary, duration_secs).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        Command::FlattenOnce {
            config,
            env_path,
            confirm_live_canary,
        } => {
            let out = run_flatten_once(&config, &env_path, confirm_live_canary).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
    }
    Ok(())
}
