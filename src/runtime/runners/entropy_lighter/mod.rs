//! Dedicated `Entropy (io: HIP-3 0.30/0.90 bps) <-> Lighter Core (Standard 0/0 bps)`
//! SequentialBounded Basis Arbitrage Runner.

#[cfg(test)]
mod batch3_tests;
#[cfg(test)]
mod clock_fee_regression_tests;
#[cfg(test)]
mod compound_shutdown_tests;
mod flatten_cli;
#[cfg(test)]
mod followup_fixes_tests;
pub(in crate::runtime::runners) mod hl_fill_telemetry;
mod hl_uncertain;
#[cfg(test)]
mod hl_uncertain_tests;
pub(in crate::runtime::runners) mod latency_probe;
pub(in crate::runtime::runners) mod latency_summary;
#[cfg(test)]
mod lbug_hardening_tests;
mod live;
pub(in crate::runtime::runners) mod live_exec;
mod live_orphan;
#[cfg(test)]
mod live_orphan_dispatch_tests;
mod live_risk;
#[cfg(test)]
mod live_risk_tests;
pub(in crate::runtime::runners) mod owned_positions;
mod passive_entry;
#[cfg(test)]
mod passive_shutdown_tests;
pub(in crate::runtime::runners) mod portfolio_slot;
pub(in crate::runtime::runners) mod preflight;
mod reconcile;
pub(in crate::runtime::runners) mod reconcile_watermark;
mod shadow;
mod shutdown;
#[cfg(test)]
mod shutdown_recovery_tests;
#[cfg(test)]
mod sync_slot_gross_tests;
pub(in crate::runtime::runners) mod telemetry;
#[cfg(test)]
mod tests;
pub(in crate::runtime::runners) mod venues;
#[cfg(test)]
mod wire_parity_tests;
pub(in crate::runtime::runners) mod ws_state;
pub(in crate::runtime) use ws_state::SharedHlPrivateWs;
#[cfg(test)]
mod ws_state_tests;

use crate::shm_book::{GenericShmBookFeed, ShmPairFeedConfig};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, ImplementationShortfallRecord};
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use flatten_cli::run_flatten_once;
pub use latency_probe::{HlLatencyProbeArgs, run_hl_latency_probe};
pub use live::run_canary_live;
pub(in crate::runtime::runners) use preflight::validate_shared_canary_config;
pub use preflight::{
    QuietDefectsPreflight, build_check_json, evaluate_quiet_defects_preflight,
    run_canary_preflight, run_check, validate_canary_live,
};
pub use shadow::{ShadowRunner, run_shadow};

const CRED_KEYS: &[&str] = &[
    "HYPERLIQUID_ACCOUNT_ADDRESS",
    "HYPERLIQUID_AGENT_PRIVATE_KEY",
    "HYPERLIQUID_VAULT_ADDRESS",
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
    HlLatencyProbe(HlLatencyProbeArgs),
}

pub fn parse_command(args: &[String]) -> Result<Command> {
    let usage = "Usage: entropy_lighter_basis --check <config.toml> | --shadow <config.toml> [--duration-secs N] [--env <file>] [--telemetry-out <path>] | --canary-preflight <config.toml> --env <file> | --canary <config.toml> --env <file> --confirm-live-canary | --flatten-once <config.toml> --env <file> --confirm-live-canary | --hl-latency-probe <config.toml> --env <file> --confirm-live-canary [--shots N] [--interval-ms N] [--set-abstraction MODE] [--revert-abstraction] [--out <path>]";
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
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            Ok(Command::Shadow {
                config,
                duration_secs,
                env,
                telemetry_out,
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
        "--hl-latency-probe" => {
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut env_path: Option<PathBuf> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut confirm_live = false;
            let mut shots = 200_usize;
            let mut interval_ms = 250_u64;
            let mut set_abstraction = None;
            let mut revert_abstraction = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--env" => {
                        i += 1;
                        env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    "--shots" => {
                        i += 1;
                        shots = args.get(i).context("missing --shots value")?.parse()?;
                    }
                    "--interval-ms" => {
                        i += 1;
                        interval_ms = args
                            .get(i)
                            .context("missing --interval-ms value")?
                            .parse()?;
                    }
                    "--set-abstraction" => {
                        i += 1;
                        let raw = args.get(i).context("missing --set-abstraction mode")?;
                        set_abstraction = Some(
                            crate::exchanges::hyperliquid::HyperliquidAbstractionMode::from_cli_str(raw)?,
                        );
                    }
                    "--revert-abstraction" => revert_abstraction = true,
                    "--out" => {
                        i += 1;
                        out_path = Some(PathBuf::from(args.get(i).context("missing --out path")?));
                    }
                    "--confirm-live-canary" => confirm_live = true,
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            ensure!(
                confirm_live,
                "--hl-latency-probe requires explicit --confirm-live-canary authorization flag"
            );
            Ok(Command::HlLatencyProbe(HlLatencyProbeArgs {
                config,
                env_path: env_path.context("--env <file> is required")?,
                shots,
                interval_ms,
                set_abstraction,
                revert_abstraction,
                out_path,
            }))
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
        cfg.hl_dex != "arcus",
        "hl_dex = 'arcus' requires arcus_lighter_basis, not entropy_lighter_basis"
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
        .user_agent("AlephTX/EntropyLighterBasis")
        .build()?)
}

pub(in crate::runtime::runners) struct ShmBookFeed {
    inner: GenericShmBookFeed,
}

impl ShmBookFeed {
    pub(in crate::runtime::runners) fn open_required(
        cfg: &EntropyLighterConfig,
    ) -> Result<Option<Self>> {
        if !cfg.shm_book_feed.enabled {
            return Ok(None);
        }
        let pair_cfg = ShmPairFeedConfig {
            enabled: cfg.shm_book_feed.enabled,
            bbo_shm_path: cfg.shm_book_feed.bbo_shm_path.clone(),
            depth_shm_path: cfg.shm_book_feed.depth_shm_path.clone(),
            symbol_id: cfg.shm_book_feed.symbol_id,
            primary_exchange_id: cfg.shm_book_feed.entropy_exchange_id,
            hedge_exchange_id: cfg.shm_book_feed.lighter_exchange_id,
        };
        let inner = GenericShmBookFeed::open(&pair_cfg)?
            .context("shm_book_feed enabled but GenericShmBookFeed::open returned None")?;
        Ok(Some(Self { inner }))
    }

    pub(in crate::runtime::runners) fn read_books_raw(
        &mut self,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let (e_snap, l_snap) = self.inner.read_pair()?;
        let e_book = NormalizedLegBook::try_from(&e_snap).ok()?;
        let l_book = NormalizedLegBook::try_from(&l_snap).ok()?;
        Some((e_book, l_book))
    }

    pub(in crate::runtime::runners) fn read_books(
        &mut self,
        cfg: &EntropyLighterConfig,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let (e_book, l_book) = self.read_books_raw()?;
        if cfg
            .to_basis_core_config()
            .book_problem(now_ms, &e_book, &l_book)
            .is_some()
        {
            return None;
        }
        Some((e_book, l_book))
    }
}

pub(in crate::runtime::runners) fn append_is_record(
    path: Option<&PathBuf>,
    rec: &ImplementationShortfallRecord,
) {
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{}", rec.to_log_json());
    }
}

pub(in crate::runtime::runners) fn check_kill_switch(path: Option<&Path>) -> Option<PathBuf> {
    path.filter(|p| p.exists()).map(Path::to_path_buf)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::runtime::runners) struct FlattenOutcome {
    pub(in crate::runtime::runners) cancel_errors: usize,
    pub(in crate::runtime::runners) flatten_errors: usize,
    pub(in crate::runtime::runners) residual_non_flat: bool,
    pub(in crate::runtime::runners) unresolved_venue_open_orders: usize,
    pub(in crate::runtime::runners) venue_verify_errors: usize,
}

pub(in crate::runtime::runners) fn can_write_clean_shutdown(
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    unresolved_active_orders: usize,
    flatten_outcome: Option<&FlattenOutcome>,
) -> bool {
    let flat_tol = Decimal::new(1, 4);
    let is_flat = inv_entropy.abs() <= flat_tol && inv_lighter.abs() <= flat_tol;
    let no_errors = flatten_outcome.is_none_or(|o| {
        o.cancel_errors == 0
            && o.flatten_errors == 0
            && o.venue_verify_errors == 0
            && o.unresolved_venue_open_orders == 0
            && !o.residual_non_flat
    });
    is_flat && unresolved_active_orders == 0 && no_errors
}

/// Async CLI entrypoint for `entropy_lighter_basis`.
pub async fn run_cli(args: &[String]) -> Result<()> {
    let clock = SystemClock;
    match parse_command(args)? {
        Command::Check { config } => run_check(&config),
        Command::Shadow {
            config,
            duration_secs,
            env,
            telemetry_out,
        } => {
            run_shadow(
                &config,
                duration_secs,
                env.as_deref(),
                telemetry_out.as_deref(),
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
        Command::HlLatencyProbe(probe_args) => run_hl_latency_probe(&probe_args, &clock).await,
    }
}

#[cfg(test)]
mod flatten_cli_tests {
    use super::*;

    #[test]
    fn flatten_once_requires_confirm_live_canary() {
        let missing = ["--flatten-once", "c.toml", "--env", ".env"].map(str::to_owned);
        assert!(parse_command(&missing).is_err());
        let ok = [
            "--flatten-once",
            "c.toml",
            "--env",
            ".env",
            "--confirm-live-canary",
        ]
        .map(str::to_owned);
        assert!(matches!(
            parse_command(&ok).unwrap(),
            Command::FlattenOnce { .. }
        ));
    }

    #[test]
    fn hl_latency_probe_requires_confirm_and_parses_options() {
        let missing = ["--hl-latency-probe", "c.toml", "--env", ".env"].map(str::to_owned);
        assert!(parse_command(&missing).is_err());

        let ok = [
            "--hl-latency-probe",
            "c.toml",
            "--env",
            ".env",
            "--shots",
            "50",
            "--interval-ms",
            "300",
            "--set-abstraction",
            "standard",
            "--revert-abstraction",
            "--out",
            "/tmp/probe.ndjson",
            "--confirm-live-canary",
        ]
        .map(str::to_owned);
        match parse_command(&ok).unwrap() {
            Command::HlLatencyProbe(p) => {
                assert_eq!(p.shots, 50);
                assert_eq!(p.interval_ms, 300);
                assert_eq!(
                    p.set_abstraction,
                    Some(crate::exchanges::hyperliquid::HyperliquidAbstractionMode::Disabled)
                );
                assert!(p.revert_abstraction);
                assert_eq!(p.out_path, Some(PathBuf::from("/tmp/probe.ndjson")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
