//! Dedicated **Track 03 (`QueuePriorityMmEngine`, Lighter Robinhood / Core)** live execution,
//! shadow observation, preflight, and flatten runner (`lighter_queue_mm`).
//!
//! Fail-closed safety separation:
//!   - `--check <config.toml>`: offline strict TOML, domain, precision, margin, and strategy validation.
//!   - `--shadow <config.toml> [--duration-secs N]`: zero-credential read-only SHM observer driving
//!     `QueuePriorityMmEngine` + `LeadVenueCancelShield` + `DefenseFsm` with zero order dispatch.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only authenticated venue check
//!     (account fee tier Standard `0`, flat start, zero open orders, live contract decimals & min
//!     order checks, worst-case initial margin fit, clean journal & daily-loss budget).
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary [--duration-secs N]`:
//!     guarded single-market live execution over `LighterTrading` (WS-first `sendtx` + private WS
//!     fills/orders/positions + `RestWafCircuitBreaker` + `LighterStandardBudget` + `ExecutionJournal`
//!     + `DailyLossGuard` + `ProcessLockGuard` + verified clean shutdown).
//!   - `--flatten-once <config.toml> --env <env_file> --confirm-live-canary`:
//!     one-shot authorized cancel-all + bounded reduce-only IOC flatten + flat verification.

pub mod cli;
pub mod config;
pub mod live;
pub mod oms;
pub mod preflight;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_wave2;
pub mod venue;

pub use cli::{Command, parse_command, run_cli};
pub use config::{LighterQueueArmConfig, LighterQueueMmConfig};
pub use preflight::{load_config, run_canary_preflight, run_check};

use crate::exchanges::lighter::trading::LighterDomain;
use anyhow::{Result, bail};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub(crate) const USAGE: &str = "Usage: lighter_queue_mm --check <config.toml> | --shadow <config.toml> [--duration-secs N] | --canary-preflight <config.toml> --env <env_file> | --canary <config.toml> --env <env_file> --confirm-live-canary [--duration-secs N] | --flatten-once <config.toml> --env <env_file> --confirm-live-canary";

pub(crate) const CRED_KEYS: &[&str] = &[
    "LIGHTER_ACCOUNT_INDEX",
    "LIGHTER_PRIVATE_KEY",
    "API_KEY_PRIVATE_KEY",
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_CHAIN_ID",
    "LIGHTER_BASE_URL",
    "LIGHTER_CANCEL_PRIVATE_KEY",
    "LIGHTER_CANCEL_API_KEY_INDEX",
    "LIGHTER_TAKER_PRIVATE_KEY",
    "LIGHTER_TAKER_API_KEY_INDEX",
    "LIGHTER_L1_ADDRESS",
];

pub(crate) fn resolve_lighter_domain(network: &str, domain: &str) -> Result<LighterDomain> {
    match (network, domain) {
        ("mainnet", "robinhood") => Ok(LighterDomain::RobinhoodMainnet),
        ("mainnet", "core") => Ok(LighterDomain::CoreMainnet),
        ("testnet", "robinhood" | "core") => Ok(LighterDomain::CoreTestnet),
        _ => bail!("unsupported network/lighter_domain '{network}/{domain}'"),
    }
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
        .user_agent("AlephTX/LighterQueueMm")
        .build()?)
}
