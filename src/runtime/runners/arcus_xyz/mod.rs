//! Dedicated `Arcus <-> Hyperliquid HIP-3 (xyz)` Basis Arbitrage Runner (`Step 1` & `Step 3`).

mod budget;
mod corporate_actions;
mod live;
mod live_exec;
mod live_exec_hl_alo;
mod live_exec_pair;
mod live_exec_seq;
mod live_exec_seq_helpers;
mod live_exec_seq_recovery;
mod live_gates;
mod live_reconcile;
mod live_shutdown;
pub(crate) use crate::runtime::pegs;
mod portfolio_config;
mod portfolio_dispatch;
mod portfolio_flatten;
mod portfolio_live;
mod portfolio_preflight;
#[cfg(test)]
mod portfolio_safety_tests;
mod portfolio_state;
mod preflight;
mod risk;
mod shadow;
mod shadow_state;
#[cfg(test)]
mod tests;
mod venues;

use crate::daily_loss::utc_day_from_ms;
use crate::exchanges::arcus::{ArcusSigner, Network as ArcusNetwork};
use crate::exchanges::hyperliquid::{
    HyperliquidSigner, Network as HlNetwork, resolve_hl_trading_account,
};
use crate::runtime::app_harness::load_credential_env_map;
use crate::strategy::arcus_xyz_basis::ArcusXyzBasisConfig;
use crate::telemetry_sink::HedgeFillRecord;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use live::run_canary_live;
pub use preflight::{load_and_preflight, run_check, run_probe_public};
pub use risk::run_manual_unlock;
pub use shadow::run_shadow;

pub(crate) const CRED_KEYS: &[&str] = &[
    "ARCUS_ACCOUNT_ADDRESS",
    "ARCUS_ACCOUNT_INDEX",
    "ARCUS_API_PRIVATE_KEY",
    "HYPERLIQUID_ACCOUNT_ADDRESS",
    "HYPERLIQUID_AGENT_PRIVATE_KEY",
    "HYPERLIQUID_VAULT_ADDRESS",
];

pub(super) struct HlCredentials {
    pub(super) master: String,
    pub(super) vault: Option<String>,
    pub(super) account: String,
    pub(super) signer: HyperliquidSigner,
}

impl HlCredentials {
    pub(super) fn from_env_map(env_map: &HashMap<String, String>) -> Result<Self> {
        let master = env_map
            .get("HYPERLIQUID_ACCOUNT_ADDRESS")
            .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
            .clone();
        let (vault, account) = resolve_hl_trading_account(
            &master,
            env_map.get("HYPERLIQUID_VAULT_ADDRESS").map(String::as_str),
        );
        let key_hex = env_map
            .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
            .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
        let signer = HyperliquidSigner::from_private_key(key_hex)
            .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
        Ok(Self {
            master,
            vault,
            account,
            signer,
        })
    }
}

pub(super) struct ArcusHlCredentials {
    pub(super) arc_addr: String,
    pub(super) arc_idx: u8,
    arc_key_bytes: [u8; 32],
    pub(super) hl: HlCredentials,
}

impl ArcusHlCredentials {
    pub(super) fn from_env_map(env_map: &HashMap<String, String>) -> Result<Self> {
        let arc_addr = env_map
            .get("ARCUS_ACCOUNT_ADDRESS")
            .context("missing ARCUS_ACCOUNT_ADDRESS")?
            .clone();
        let arc_idx: u8 = env_map
            .get("ARCUS_ACCOUNT_INDEX")
            .map(String::as_str)
            .unwrap_or("0")
            .parse()
            .context("invalid ARCUS_ACCOUNT_INDEX")?;
        let arc_key_hex = env_map
            .get("ARCUS_API_PRIVATE_KEY")
            .context("missing ARCUS_API_PRIVATE_KEY")?;
        let mut arc_key_bytes = [0_u8; 32];
        hex::decode_to_slice(
            arc_key_hex.strip_prefix("0x").unwrap_or(arc_key_hex),
            &mut arc_key_bytes,
        )
        .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be a 32-byte hex signing key"))?;
        let hl = HlCredentials::from_env_map(env_map)?;
        Ok(Self {
            arc_addr,
            arc_idx,
            arc_key_bytes,
            hl,
        })
    }

    pub(super) fn arcus_signer(&self) -> Result<ArcusSigner> {
        ArcusSigner::new(
            SigningKey::from_bytes(&self.arc_key_bytes),
            &self.arc_addr,
            self.arc_idx,
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Check {
        config: PathBuf,
    },
    ProbePegs {
        config: PathBuf,
    },
    ProbePublic {
        samples: usize,
        arcus_symbol: String,
        hl_dex: String,
        hl_coin: String,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
        env: Option<PathBuf>,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
    },
    ManualUnlock {
        config: PathBuf,
        reason: String,
    },
    PortfolioCheck {
        config: PathBuf,
    },
    PortfolioPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    PortfolioCanary {
        config: PathBuf,
        env_path: PathBuf,
    },
    PortfolioFlattenOnce {
        config: PathBuf,
        env_path: PathBuf,
        reconcile_journal: bool,
    },
    PortfolioSyncLeverage {
        config: PathBuf,
        env_path: PathBuf,
        leverage: u32,
        add_isolated_margin_usd: Option<u32>,
    },
}

pub fn parse_command(args: &[String]) -> Result<Command> {
    let usage = "Usage: arcus_xyz_basis --check <config.toml> | --probe-pegs <config.toml> | --probe-public [--samples N] [--arcus-symbol S] [--hl-dex D] [--hl-coin C] | --shadow <config.toml> [--duration-secs N] [--env <file>] | --canary-preflight <config.toml> --env <file> | --canary <config.toml> --env <file> --confirm-live-canary | --manual-unlock <config.toml> --reason <text> | --portfolio-check <portfolio.toml> | --portfolio-preflight <portfolio.toml> --env <file> | --portfolio-canary <portfolio.toml> --env <file> --confirm-live-canary | --portfolio-flatten-once <portfolio.toml> --env <file> --confirm-live-canary [--reconcile-journal] | --portfolio-sync-leverage <portfolio.toml> --env <file> --confirm-live-canary [--leverage N] [--add-isolated-margin-usd X]";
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
        "--probe-pegs" => {
            ensure!(args.len() == 2, "{usage}");
            Ok(Command::ProbePegs {
                config: PathBuf::from(&args[1]),
            })
        }
        "--probe-public" => parse_probe_public(&args[1..], usage),
        "--shadow" => parse_shadow(&args[1..], usage),
        "--canary-preflight" | "--canary" => parse_canary(first == "--canary", &args[1..], usage),
        "--manual-unlock" => parse_manual_unlock(&args[1..], usage),
        "--portfolio-check" => {
            ensure!(args.len() == 2, "{usage}");
            Ok(Command::PortfolioCheck {
                config: PathBuf::from(&args[1]),
            })
        }
        "--portfolio-preflight" | "--portfolio-canary" => {
            let live = first == "--portfolio-canary";
            match parse_canary(live, &args[1..], usage)? {
                Command::CanaryPreflight { config, env_path } => {
                    Ok(Command::PortfolioPreflight { config, env_path })
                }
                Command::CanaryLive { config, env_path } => {
                    Ok(Command::PortfolioCanary { config, env_path })
                }
                _ => bail!("{usage}"),
            }
        }
        "--portfolio-flatten-once" => parse_portfolio_flatten(&args[1..], usage),
        "--portfolio-sync-leverage" => parse_portfolio_sync_leverage(&args[1..], usage),
        _ => bail!("{usage}"),
    }
}

fn parse_probe_public(args: &[String], usage: &str) -> Result<Command> {
    let mut samples = 5_usize;
    let mut arcus_symbol = String::from("ANT-USD");
    let mut hl_dex = String::from("xyz");
    let mut hl_coin = String::from("xyz:ANT");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--samples" => {
                i += 1;
                samples = args.get(i).context("missing --samples value")?.parse()?;
                ensure!((1..=50).contains(&samples), "--samples must be in 1..=50");
            }
            "--arcus-symbol" => {
                i += 1;
                arcus_symbol = args.get(i).context("missing --arcus-symbol")?.clone();
            }
            "--hl-dex" => {
                i += 1;
                hl_dex = args.get(i).context("missing --hl-dex")?.clone();
            }
            "--hl-coin" => {
                i += 1;
                hl_coin = args.get(i).context("missing --hl-coin")?.clone();
            }
            other => bail!("unknown flag {other}\n{usage}"),
        }
        i += 1;
    }
    Ok(Command::ProbePublic {
        samples,
        arcus_symbol,
        hl_dex,
        hl_coin,
    })
}

fn parse_shadow(args: &[String], usage: &str) -> Result<Command> {
    let config = PathBuf::from(args.first().context(usage.to_owned())?);
    let mut duration_secs = 0_u64;
    let mut env: Option<PathBuf> = None;
    let mut i = 1;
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
            other => bail!("unknown flag {other}\n{usage}"),
        }
        i += 1;
    }
    Ok(Command::Shadow {
        config,
        duration_secs,
        env,
    })
}

fn parse_canary(is_live: bool, args: &[String], usage: &str) -> Result<Command> {
    let config = PathBuf::from(args.first().context(usage.to_owned())?);
    let mut env_path: Option<PathBuf> = None;
    let mut confirm_live = false;
    let mut i = 1;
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
    } else {
        Ok(Command::CanaryPreflight { config, env_path })
    }
}

fn parse_portfolio_flatten(args: &[String], usage: &str) -> Result<Command> {
    let config = PathBuf::from(args.first().context(usage.to_owned())?);
    let mut env_path: Option<PathBuf> = None;
    let mut confirm_live = false;
    let mut reconcile_journal = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--env" => {
                i += 1;
                env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
            }
            "--confirm-live-canary" => confirm_live = true,
            "--reconcile-journal" => reconcile_journal = true,
            other => bail!("unknown flag {other}\n{usage}"),
        }
        i += 1;
    }
    let env_path = env_path.context("--env <file> is required")?;
    ensure!(
        confirm_live,
        "--portfolio-flatten-once requires explicit --confirm-live-canary authorization flag"
    );
    Ok(Command::PortfolioFlattenOnce {
        config,
        env_path,
        reconcile_journal,
    })
}

fn parse_portfolio_sync_leverage(args: &[String], usage: &str) -> Result<Command> {
    let config = PathBuf::from(args.first().context(usage.to_owned())?);
    let mut env_path: Option<PathBuf> = None;
    let mut confirm_live = false;
    let mut leverage = 2_u32;
    let mut add_isolated_margin_usd: Option<u32> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--env" => {
                i += 1;
                env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
            }
            "--confirm-live-canary" => confirm_live = true,
            "--leverage" => {
                i += 1;
                leverage = args.get(i).context("missing --leverage value")?.parse()?;
                ensure!((1..=5).contains(&leverage), "--leverage must be in 1..=5");
            }
            "--add-isolated-margin-usd" => {
                i += 1;
                let usd: u32 = args
                    .get(i)
                    .context("missing --add-isolated-margin-usd value")?
                    .parse()?;
                ensure!(
                    (1..=50).contains(&usd),
                    "--add-isolated-margin-usd must be in 1..=50"
                );
                add_isolated_margin_usd = Some(usd);
            }
            other => bail!("unknown flag {other}\n{usage}"),
        }
        i += 1;
    }
    let env_path = env_path.context("--env <file> is required")?;
    ensure!(
        confirm_live,
        "--portfolio-sync-leverage requires explicit --confirm-live-canary authorization flag"
    );
    Ok(Command::PortfolioSyncLeverage {
        config,
        env_path,
        leverage,
        add_isolated_margin_usd,
    })
}

fn parse_manual_unlock(args: &[String], usage: &str) -> Result<Command> {
    let config = PathBuf::from(args.first().context(usage.to_owned())?);
    let mut reason: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--reason" => {
                i += 1;
                reason = Some(args.get(i).context("missing --reason text")?.clone());
            }
            other => bail!("unknown flag {other}\n{usage}"),
        }
        i += 1;
    }
    let reason = reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .context("--reason <non-empty text> is required for --manual-unlock")?;
    Ok(Command::ManualUnlock { config, reason })
}

pub fn load_config(path: &Path) -> Result<ArcusXyzBasisConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: ArcusXyzBasisConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

pub(crate) fn read_env(path: &Path) -> Result<HashMap<String, String>> {
    load_credential_env_map(path, CRED_KEYS)
}

pub(crate) fn parse_networks(network: &str) -> Result<(ArcusNetwork, HlNetwork)> {
    match network {
        "mainnet" => Ok((ArcusNetwork::Mainnet, HlNetwork::Mainnet)),
        "testnet" => Ok((ArcusNetwork::Testnet, HlNetwork::Testnet)),
        other => bail!("unsupported network {other}"),
    }
}

pub(crate) fn utc_day_from_clock<C: Clock>(clock: &C) -> i32 {
    utc_day_from_ms(clock.now_unix_ms())
}

pub(crate) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_owned();
    out.push(suffix);
    PathBuf::from(out)
}

pub(crate) fn shadow_daily_loss_state_path(live_path: &Path) -> PathBuf {
    append_path_suffix(live_path, ".shadow")
}

pub(crate) fn effective_halt_state_path(cfg: &ArcusXyzBasisConfig) -> PathBuf {
    cfg.halt_state_path
        .clone()
        .unwrap_or_else(|| append_path_suffix(&cfg.daily_loss_state_path, ".halt.json"))
}

pub(crate) async fn retry_with_backoff<T, F, Fut>(
    max_attempts: usize,
    base_backoff_ms: u64,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        match op().await {
            Ok(val) => return Ok(val),
            Err(err) if attempt + 1 < attempts => {
                let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
                let mut delay_ms = base_backoff_ms.saturating_mul(1_u64 << shift);
                if base_backoff_ms > 0
                    && crate::order_budget::looks_like_rate_limit_error(&format!("{err:#}"))
                {
                    delay_ms = delay_ms.max(2_000);
                }
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("attempts >= 1 guarantees loop returns")
}

pub(crate) fn build_xyz_hedge_fill_record(
    client_order_id: String,
    xyz_delta: Decimal,
    avg_price: Option<Decimal>,
    limit_price: Decimal,
    position_after: Decimal,
    fee_rate: f64,
) -> Option<HedgeFillRecord> {
    if xyz_delta == Decimal::ZERO || client_order_id.is_empty() {
        return None;
    }
    let side = if xyz_delta > Decimal::ZERO {
        "buy"
    } else {
        "sell"
    };
    let size = xyz_delta
        .abs()
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let (chosen_price, price_source) = match avg_price.filter(|p| *p > Decimal::ZERO) {
        Some(fill_px) => (fill_px, "fill"),
        None => (limit_price, "limit"),
    };
    let price = chosen_price
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let pos_after = position_after.to_f64().filter(|v| v.is_finite())?;
    let fee = if fee_rate.is_finite() && fee_rate >= 0.0 {
        size * price * fee_rate
    } else {
        0.0
    };
    Some(HedgeFillRecord {
        venue: "hyperliquid_xyz",
        client_order_id,
        side,
        size,
        price,
        price_source,
        fee,
        fee_source: "configured_rate",
        position_after: pos_after,
    })
}

/// Async CLI entrypoint for `arcus_xyz_basis`.
pub async fn run_cli(args: &[String]) -> Result<()> {
    let clock = SystemClock;
    match parse_command(args)? {
        Command::Check { config } => run_check(&config, &clock),
        Command::ProbePegs { config } => {
            let cfg = load_config(&config)?;
            let snapshot = pegs::probe_once(
                cfg.live_peg_sources_enabled,
                cfg.tail_risk.max_future_skew_ms,
                &clock,
            )
            .await?;
            let now_ms = clock.now_unix_ms();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "live_peg_sources_enabled": cfg.live_peg_sources_enabled,
                    "observed_ms": now_ms,
                    "live_peg_coverage": snapshot.coverage(now_ms, &cfg.tail_risk),
                }))?
            );
            Ok(())
        }
        Command::ProbePublic {
            samples,
            arcus_symbol,
            hl_dex,
            hl_coin,
        } => run_probe_public(samples, &arcus_symbol, &hl_dex, &hl_coin, &clock).await,
        Command::Shadow {
            config,
            duration_secs,
            env,
        } => run_shadow(&config, duration_secs, env.as_deref(), &clock).await,
        Command::CanaryPreflight { config, env_path } => {
            preflight::run_canary_preflight(&config, &env_path, &clock).await
        }
        Command::CanaryLive { config, env_path } => {
            run_canary_live(&config, &env_path, &clock).await
        }
        Command::ManualUnlock { config, reason } => run_manual_unlock(&config, &reason, &clock),
        Command::PortfolioCheck { config } => {
            portfolio_preflight::run_portfolio_check(&config, &clock)
        }
        Command::PortfolioPreflight { config, env_path } => {
            portfolio_preflight::run_portfolio_preflight(&config, &env_path, &clock).await
        }
        Command::PortfolioCanary { config, env_path } => {
            portfolio_live::run_portfolio_canary(&config, &env_path, &clock).await
        }
        Command::PortfolioFlattenOnce {
            config,
            env_path,
            reconcile_journal,
        } => {
            portfolio_flatten::run_portfolio_flatten_once(
                &config,
                &env_path,
                reconcile_journal,
                &clock,
            )
            .await
        }
        Command::PortfolioSyncLeverage {
            config,
            env_path,
            leverage,
            add_isolated_margin_usd,
        } => {
            portfolio_flatten::run_portfolio_sync_leverage(
                &config,
                &env_path,
                leverage,
                add_isolated_margin_usd,
            )
            .await
        }
    }
}
