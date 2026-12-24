//! Dedicated `Arcus Core (Level 0) <-> Lighter Core (Standard 0/0 bps)`
//! SequentialBounded Basis Arbitrage Runner.

mod arcus_exec;
mod flatten_cli;
mod lease_recovery;
mod live;
mod live_exec;
mod preflight;
mod shadow;
mod shutdown;
#[cfg(test)]
mod tests;
mod venues;

pub(super) use super::entropy_lighter::{
    FlattenOutcome, ShmBookFeed, append_is_record, can_write_clean_shutdown, check_kill_switch,
    evaluate_quiet_defects_preflight,
};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use flatten_cli::run_flatten_once;
pub use live::run_canary_live;
pub use preflight::{build_check_json, run_canary_preflight, run_check, validate_canary_live};
pub use shadow::{
    ArcusShadowRunner, ShadowFillModel, ShadowTradePrint, run_shadow, run_shadow_with_fill_model,
};

const CRED_KEYS: &[&str] = &[
    "ARCUS_ACCOUNT_ADDRESS",
    "ARCUS_ACCOUNT_INDEX",
    "ARCUS_API_PRIVATE_KEY",
    "LIGHTER_ACCOUNT_INDEX",
    "LIGHTER_PRIVATE_KEY",
    "API_KEY_PRIVATE_KEY",
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_CANCEL_PRIVATE_KEY",
    "LIGHTER_CANCEL_API_KEY_INDEX",
    "LIGHTER_TAKER_PRIVATE_KEY",
    "LIGHTER_TAKER_API_KEY_INDEX",
    "LIGHTER_CHAIN_ID",
    "LIGHTER_BASE_URL",
    "LIGHTER_L1_ADDRESS",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Check {
        config: PathBuf,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
        env: Option<PathBuf>,
        telemetry_out: Option<PathBuf>,
        fill_model: ShadowFillModel,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
    },
    FlattenOnce {
        config: PathBuf,
        env_path: PathBuf,
    },
}

pub fn parse_command(args: &[String]) -> Result<Command> {
    let usage = "Usage: arcus_lighter_basis --check <config.toml> | --shadow <config.toml> [--duration-secs N] [--env <file>] [--telemetry-out <path>] [--fill-model wiring_diagnostic|conservative_queue_passive] | --canary-preflight <config.toml> --env <file> | --canary <config.toml> --env <file> --confirm-live-canary | --flatten-once <config.toml> --env <file> --confirm-live-canary";
    let Some(first) = args.first().map(String::as_str) else {
        bail!("{usage}");
    };
    match first {
        "--check" => {
            ensure!(args.len() == 2, "{usage}");
            Ok(Command::Check {
                config: PathBuf::from(&args[1]),
            })
        }
        "--shadow" => {
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut duration_secs = 0_u64;
            let mut env: Option<PathBuf> = None;
            let mut telemetry_out: Option<PathBuf> = None;
            let mut fill_model = ShadowFillModel::WiringDiagnostic;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--duration-secs" => {
                        i += 1;
                        duration_secs = args
                            .get(i)
                            .context("missing --duration-secs value")?
                            .parse()?;
                    }
                    "--env" => {
                        i += 1;
                        env = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    "--telemetry-out" => {
                        i += 1;
                        telemetry_out = Some(PathBuf::from(
                            args.get(i).context("missing --telemetry-out path")?,
                        ));
                    }
                    "--fill-model" => {
                        i += 1;
                        fill_model = ShadowFillModel::parse_cli(
                            args.get(i).context("missing --fill-model value")?,
                        )?;
                    }
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            Ok(Command::Shadow {
                config,
                duration_secs,
                env,
                telemetry_out,
                fill_model,
            })
        }
        "--canary-preflight" | "--canary" | "--flatten-once" => {
            let is_live = first == "--canary";
            let is_flatten = first == "--flatten-once";
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut env_path: Option<PathBuf> = None;
            let mut confirm_live = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--env" => {
                        i += 1;
                        env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    "--confirm-live-canary" => confirm_live = true,
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            let env_path = env_path.context("--env <file> is required")?;
            if is_live {
                ensure!(
                    confirm_live,
                    "--canary requires explicit --confirm-live-canary authorization flag"
                );
                Ok(Command::CanaryLive { config, env_path })
            } else if is_flatten {
                ensure!(
                    confirm_live,
                    "--flatten-once requires explicit --confirm-live-canary authorization flag"
                );
                Ok(Command::FlattenOnce { config, env_path })
            } else {
                Ok(Command::CanaryPreflight { config, env_path })
            }
        }
        _ => bail!("{usage}"),
    }
}

pub fn load_config(path: &Path) -> Result<EntropyLighterConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: EntropyLighterConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    ensure!(
        cfg.hl_dex == "arcus",
        "arcus_lighter_basis requires hl_dex = 'arcus'; got '{}'",
        cfg.hl_dex
    );
    Ok(cfg)
}

pub(crate) fn read_env_map(path: &Path) -> Result<HashMap<String, String>> {
    crate::runtime::app_harness::load_credential_env_map(path, CRED_KEYS)
}

pub(crate) fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/ArcusLighterBasis")
        .build()?)
}

/// Async CLI entrypoint for `arcus_lighter_basis`.
pub async fn run_cli(args: &[String]) -> Result<()> {
    let clock = SystemClock;
    match parse_command(args)? {
        Command::Check { config } => run_check(&config),
        Command::Shadow {
            config,
            duration_secs,
            env,
            telemetry_out,
            fill_model,
        } => {
            run_shadow_with_fill_model(
                &config,
                duration_secs,
                env.as_deref(),
                telemetry_out.as_deref(),
                fill_model,
                &clock,
            )
            .await
        }
        Command::CanaryPreflight { config, env_path } => {
            run_canary_preflight(&config, &env_path, &clock).await
        }
        Command::CanaryLive { config, env_path } => {
            run_canary_live(&config, &env_path, &clock).await
        }
        Command::FlattenOnce { config, env_path } => {
            run_flatten_once(&config, &env_path, &clock).await
        }
    }
}
